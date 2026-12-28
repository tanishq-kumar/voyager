# voyager CLI reference

`voyager` is the command-line interface for Voyager OGM. It compiles and validates Query Spec v1 JSON documents, runs raw or compiled queries, prints query plans, opens an interactive multi-engine shell, introspects live schemas, manages versioned schema migrations, and reports connection diagnostics. This reference documents every command, flag, default and behaviour in the current binary; for a short overview see [README.md](../README.md), and for recorded demonstrations see [GALLERY.md](GALLERY.md).

## Table of contents

- [Install](#install)
- [Connecting](#connecting)
  - [Connection flags](#connection-flags)
  - [URI forms by engine](#uri-forms-by-engine)
  - [Resolution order](#resolution-order)
  - [Named profiles and `voyager.toml`](#named-profiles-and-voyagertoml)
  - [Credentials and password environment variables](#credentials-and-password-environment-variables)
  - [TLS](#tls)
  - [Engine-specific connection behaviour](#engine-specific-connection-behaviour)
  - [JSON engine and protocol fields](#json-engine-and-protocol-fields)
  - [`voyager trust`](#voyager-trust)
- [Commands](#commands)
  - [`voyager compile`](#voyager-compile)
  - [`voyager exec`](#voyager-exec)
  - [`voyager explain`](#voyager-explain)
  - [`voyager shell`](#voyager-shell)
  - [`voyager validate`](#voyager-validate)
  - [`voyager fmt`](#voyager-fmt)
  - [`voyager introspect`](#voyager-introspect)
  - [`voyager migrate`](#voyager-migrate)
  - [`voyager init`](#voyager-init)
  - [`voyager config`](#voyager-config)
  - [`voyager doctor`](#voyager-doctor)
  - [`voyager errors`](#voyager-errors)
  - [`voyager completions`](#voyager-completions)
- [Output, colour and interactivity](#output-colour-and-interactivity)
- [Exit codes](#exit-codes)
- [MSRV](#msrv)
- [License](#license)

## Install

### Prebuilt binaries (GitHub Releases)

Archives for Linux (`x86_64-unknown-linux-gnu`, static `x86_64-unknown-linux-musl`, `aarch64-unknown-linux-gnu`), macOS (`aarch64-apple-darwin`, `x86_64-apple-darwin`) and Windows (`x86_64-pc-windows-msvc`) are attached to every [GitHub Release](https://github.com/tanishq-kumar/voyager/releases) as `voyager-cli-v<version>-<target>.tar.gz` (or `.zip` on Windows), alongside `SHA256SUMS` and GitHub build provenance attestations. macOS and Windows binaries are not OS code-signed yet. The Linux `-gnu` binaries need glibc 2.28 or newer (Debian 10+, Ubuntu 20.04+, RHEL 8+); the static `musl` binary runs on any x86_64 Linux, including Alpine.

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

In a `uv` project, use `uv add "voyager-ogm[cli]"` or `uv pip install` with the same package names. Check the installed version:

```bash
voyager --version
```

### The `voy` alias

`voy` is a short alias for `voyager`. The release archives include it: a symlink on Linux and macOS, and a `voy.cmd` shim on Windows. `cargo install`, `cargo binstall` and `pip` install only `voyager`: the PyPI wheel is built with maturin `bindings = "bin"`, which maps the single compiled Cargo binary to one console script and has no alias/shim entry, while a second Cargo binary would duplicate the executable in every wheel. Add the alias yourself if you want it:

```bash
alias voy=voyager                # bash / zsh
```

```powershell
Set-Alias voy voyager            # PowerShell
```

## Connecting

### Connection flags

`doctor`, `introspect`, `exec`, `explain`, `shell`, every `migrate` subcommand that opens a connection, and `config show` accept the same flags with the same meaning:

| Flag | Meaning |
| :--- | :--- |
| `-p`, `--profile <PROFILE>` | Named profile from `voyager.toml`, `pyproject.toml` or the user config |
| `--uri <URI>` | Connection URI; see [URI forms by engine](#uri-forms-by-engine) |
| `--database <NAME>` | Target database name, overriding the URI path and profile database |
| `--graph-name <NAME>` | Target graph name for FalkorDB, PostgreSQL SQL/PGQ and Apache AGE |
| `--dialect <DIALECT>` | Target dialect override; overrides the profile and `VOYAGER_DIALECT` |
| `--username <USER>` | Username, overriding URI userinfo and profile username |
| `--password-env <VAR>` | Environment variable holding the password; passwords are never accepted on the command line |
| `--env-file <PATH>` | Global flag that loads `KEY=value` variables from an explicit `.env` file |

`exec`, `explain` and `shell` also accept `--read-only` to tighten a writable profile and `--allow-destructive` to lift a protected profile's destructive-statement block.

`migrate status`, `plan`, `apply`, `downgrade`, `lint` and `validate` accept `--migrations-dir <DIR>` for the migrations directory (`--dir` remains a visible alias, not a deprecated spelling); `migrate drift`, `unlock` and `progress clear` use the configured `[migrations] directory` instead.

On Redis/FalkorDB the graph name selects the graph database. It comes from `--graph-name`, a profile `graph_name`, or a URI `?graph=`/`?graph_name=` parameter or `/graph` path segment. `--database` (or a profile `database`) is still accepted as the graph name when none of those is set, but the CLI recommends `--graph-name` with a warning. Read-only commands (`config show`, `doctor`, `introspect`, `migrate status`) do not create a FalkorDB graph as a side effect of inspecting it.

Values for `--database`, `--graph-name` and `--dialect` are trimmed; a value that is empty after trimming counts as unset.

### URI forms by engine

| Engine | URI schemes | Notes |
| :--- | :--- | :--- |
| Neo4j | `bolt://`, `neo4j://` | TLS: `bolt+s://`, `neo4j+s://` (verified) and `bolt+ssc://`, `neo4j+ssc://` (self-signed) |
| Memgraph | `bolt://`, `memgraph://` | TLS: `bolt+s://`, `memgraph+s://`, `bolt+ssc://`, `memgraph+ssc://` |
| FalkorDB | `redis://`, `falkordb://`, `valkey://` | TLS: `rediss://`, `falkordbs://`, `valkeys://`; graph name via flags, profile or URI as described above |
| PostgreSQL SQL/PGQ | `postgresql://`, `postgres://` | TLS: `postgresql+s://`, `postgres+s://` (verified) and the `+ssc` variants; `introspect` needs `?graph=<name>` |
| Apache AGE | `age://` or `postgresql://...?dialect=age` | TLS: `age+s://`, `age+ssc://` and the PostgreSQL TLS schemes |
| DuckDB (embedded) | `duckdb:///path/to/file`, `duckdb://:memory:`, `duckdb://` | Not reachable over a network; `doctor` reports it without opening the database and `exec`/`shell` cannot open it through a URI |

The default ports are 7687 for Bolt, 5432 for PostgreSQL and 6379 for Redis/FalkorDB. Optional namespace prefixes such as `voyager:` or `voyager+native:` are accepted by the URI parser. The `voyager` CLI does not target embedded Relate; use the Python SDK for Relate.

### Resolution order

The resolver merges configuration in this precedence order:

1. CLI flag (`--uri`, `--database`, `--graph-name`, `--dialect`, `--username`, `--password-env`, `--profile`).
2. Environment variable (`VOYAGER_URI`, `VOYAGER_PROFILE`, `VOYAGER_DIALECT`, `VOYAGER_OPTIMIZE`, `NO_COLOR`) from the process first and the `--env-file` second.
3. Project configuration (`.voyager.local.toml`, then `voyager.toml` or `pyproject.toml [tool.voyager]`, then the user config `~/.config/voyager/config.toml`).
4. The active profile's defaults.

`--env-file` uses the same `KEY=value` syntax as a `.env` file, with an optional `export ` prefix, `#` comment lines and single/double-quoted values. An unquoted inline ` # comment` is stripped from the value, while a `#` inside a quoted value (or with no whitespace before it) is kept:

```dotenv
VOYAGER_DIALECT=cypher # local override
VOYAGER_PASSWORD="p#ss # word"
```

`[project] default_profile` and `VOYAGER_PROFILE` select a profile without `--profile`; if neither is set and a `[profiles.default]` exists, that profile is used. An explicit `--profile` or `VOYAGER_PROFILE` makes that profile's URI win over `VOYAGER_URI`; without an explicit profile, `VOYAGER_URI` wins over the `default_profile` URI. Profile credentials are used only when that profile's URI is the target, so `--uri` and `VOYAGER_URI` never receive another profile's password.

When a connection URI is present and neither `--dialect`, `VOYAGER_DIALECT`, a profile, nor an explicit `[defaults] dialect` sets one, the dialect is inferred from the URI scheme: `bolt://`/`neo4j://`/`memgraph://` -> `cypher`, `redis://`/`falkordb://`/`valkey://` -> `falkordb`, `age://` or a PostgreSQL URI with `?dialect=age` -> `age`, `postgresql://` -> `sql_pgq`, and `duckdb://` -> `duck_pgq`. An explicit `[defaults] dialect = "cypher"` therefore keeps openCypher even on a PostgreSQL URI.

### Named profiles and `voyager.toml`

The project file is `voyager.toml`, or `[tool.voyager]` in `pyproject.toml`; the local override is `.voyager.local.toml`, and the user config is `~/.config/voyager/config.toml`. The supported sections and built-in defaults are:

| Section | Keys and defaults |
| :--- | :--- |
| `[project]` | `name`, `default_profile`, `schema_command` (trust-gated) |
| `[migrations]` | `directory` (default `migrations`), `sum_file`, `default_target`, `lock_ttl_seconds` (default `300`) |
| `[defaults]` | `dialect` (default `cypher`), `limit` (default `100`; `0` disables the cap), `optimize` (default `true`), `optimization_level` (default `standard`), `enable_identity_map` (default `true`), `sample_size` (default `1000`) |
| `[ui]` | `color` (default `true`), `format` (default `text`; also `json`) |
| `[shell]` | `auto_refresh` (default `false`), `datatypes` (default `true`) |
| `[codegen]` | `output_dir`, `language`, `target` |
| `[profiles.<name>]` | `uri`, `username`, `password_env`, `password`, `dialect`, `graph_name`, `database`, `read_only`, `protected`, `allow_destructive`, `allow_unsupported` |

Upward project config discovery checks `voyager.toml` (or `pyproject.toml` `[tool.voyager]`) and `.voyager.local.toml`, stopping at `HOME`, `.git` and filesystem boundaries and emitting a coded hint when a config file lies above those boundaries or is skipped on Unix because its owner is neither the current user nor root (on non-Unix platforms such as Windows, file-ownership checks are not enforced). Symlinked `voyager.toml`, `.voyager.local.toml` and `pyproject.toml` files that define `[tool.voyager]` are rejected with `CONFIG_ERROR`; a symlinked `pyproject.toml` without `[tool.voyager]` is ignored, and the user config layer `~/.config/voyager/config.toml` is unaffected.

A `.voyager.local.toml` that is tracked by git, or whose tracking status cannot be determined (for example when `git` is unavailable, failing closed), is treated as a committed layer, so plaintext `password` values and non-allowlisted `password_env` names are refused there unless `--password-env` or `voyager trust` is used. Committed profiles only honour exact credential variable names (`VOYAGER_PASSWORD`, `VOYAGER_<NAME>_PASSWORD`, `NEO4J_PASSWORD`, `MEMGRAPH_PASSWORD`, `FALKORDB_PASSWORD`, `PGPASSWORD`, `POSTGRES_PASSWORD`, `AGE_PASSWORD`, excluding `*_URI`/`*_URL`/`*_DSN`) unless `voyager trust` records them (bound per profile to its committed URI scheme and `host:port`, so changing a committed URI invalidates approval) or `--password-env` is passed. Committed `[migrations]` paths must resolve inside the project root.

`voyager config show` accepts `--password-env` as the same per-invocation escape hatch as `exec` and the migration commands: it lets a committed profile's `password_env` name load for that one command without a `voyager trust` record, and it never prints the secret. Prefer `voyager trust` to approve the variable persistently.

### Credentials and password environment variables

Credentials are optional. A URI can carry them in its userinfo, `--username` overrides the URI username, and `--password-env VAR` reads the password from an environment variable. Passwords are never accepted on the command line and the CLI does not prompt for one; an unset environment variable is a usage error (exit `2`, `MISSING_CREDENTIALS`). A password without a username is also an error.

With no username and no password, `doctor` connects without authentication. Each protocol does this differently:

| Protocol | No credentials |
| :--- | :--- |
| Bolt (`bolt://`, `neo4j://`, `memgraph://`) | Sends the Bolt `none` authentication scheme. Servers with authentication enabled reject this. |
| Redis/FalkorDB (`redis://`, `falkordb://`) | Sends `HELLO 3` without `AUTH`. Servers with a password reject this with `WRONGPASS`/`NOAUTH`. |
| PostgreSQL/AGE (`postgresql://`, `age://`) | Not possible: the startup message must name a role, so a username is required. |

So `voyager doctor --uri bolt://localhost:7688` checks a Memgraph instance that has authentication disabled, and `voyager doctor --uri redis://localhost:6379` checks a FalkorDB instance that has no password. PostgreSQL URIs must name a user, either in the URI (`postgresql://postgres@localhost:5432/voyager_graph`) or with `--username`. For servers that do require authentication, keep the credentials in the URI or pass `--username` plus `--password-env`.

### TLS

TLS URIs (`bolt+s://`, `bolt+ssc://`, `rediss://`, PostgreSQL `sslmode`, and their engine-specific variants listed above) work as in `voyager-drivers`. A private CA, a client certificate or a server name override are URI parameters:

| Parameter | PostgreSQL alias | Meaning |
| :--- | :--- | :--- |
| `tls_ca_file` | `sslrootcert` | PEM bundle of trusted CA certificates (replaces the system roots); `system` selects the system roots and implies verified TLS |
| `tls_cert_file` | `sslcert` | PEM client certificate chain for mutual TLS |
| `tls_key_file` | `sslkey` | PEM private key (PKCS#8, PKCS#1 or SEC1) for the client certificate |
| `tls_server_name` | | Name sent as SNI and checked against the server certificate instead of the URI host |

PostgreSQL also accepts `?sslmode=disable|allow|prefer|require|verify-ca|verify-full`. A TLS scheme can be strengthened by a parameter but never weakened. The reported protocol ends in `over TLS` when the connection is encrypted. A build without the `tls` feature fails a TLS URI with a message naming the missing feature.

### Engine-specific connection behaviour

FalkorDB 6.x serves only the Redis protocol on port 6379 and has no Bolt listener. The FalkorDB-over-Bolt path is tested against the opt-in `falkordb-bolt` service in `containers/compose.yaml` (FalkorDB 4.14.0, started with `--profile falkordb-bolt`, host port 7689). A bare `bolt://` connection to that service reports `engine: falkordb` with `protocol: bolt`: the driver detects it from the Bolt handshake (FalkorDB reports the `Neo4j/5.13.x` compatibility agent together with a UUID connection id), so `doctor`, `exec`, `explain`, `introspect` and `shell` select FalkorDB rather than Neo4j. An explicit FalkorDB agent is also recognised, while any other agent keeps its reported product even when its connection id is a UUID. A product reported by the Bolt handshake (Neo4j, Memgraph or FalkorDB) selects the shell lexical preset and guardrail target before an explicit `--dialect falkordb` or `--dialect memgraph`; the explicit dialect is used when the product is missing or unrecognised, while the protocol-inferred dialect for a bare `bolt://` URI stays `cypher`; pass `--dialect falkordb` when the server product is not recognised. `doctor` reports the raw compatibility agent (for example `Neo4j/5.13.0`) as `server_version` for this path because the server exposes no FalkorDB version over Bolt.

FalkorDB over Bolt ignores Bolt `mode: "r"` and has no plan-only `EXPLAIN`: `explain` on a FalkorDB-over-Bolt connection (detected, or an explicit `--dialect falkordb` on a `bolt://` URI) is refused with `UNSUPPORTED_FEATURE` unless `--analyze` is given, and a read-only connection rejects mutating statements client-side with `READ_ONLY_VIOLATION` before sending them. A Bolt connection whose server product is not positively recognised as Neo4j or Memgraph (including unrecognised or missing products) applies the same client-side rejection. The classifier is lexical, so bare identifiers spelled like mutation keywords (for example `n.create`, `n.set`, `:Set`, `:Delete`) are also refused; backticked identifiers are treated as quoted names. Use a `redis://` URI for server-side `GRAPH.RO_QUERY` if you need those identifiers. FalkorDB over Bolt also ignores `ROLLBACK`, so `shell` `:begin` (and any other explicit transaction) is refused with `UNSUPPORTED_FEATURE` (exit `5`) and the message `FalkorDB does not support transactions over Bolt: Bolt ROLLBACK is not honoured; use auto-commit statements or a redis:// URI`; auto-commit statements and `voyager migrate` (which already uses the graph-engine single-write path) keep working.

DuckDB is embedded and is not opened over a URI, so `doctor --uri duckdb://...` reports the embedded engine without opening the database or sending a ping. `exec` and `shell` cannot open an embedded DuckDB database through a connection URI; use the Python SDK for embedded execution.

### JSON engine and protocol fields

JSON reporters use two separate keys: `protocol` is the wire protocol (`bolt`, `postgres`, `redis`, `duckdb`) and `engine` is the server product detected from the handshake (`neo4j`, `memgraph`, `falkordb`, `postgresql`, `age`, `duckdb`). Commands that never handshake (`config show`, and `migrate plan|lint` without a connection) report `engine` as `null` and keep `protocol` and the resolved dialect. `doctor` adds `protocol_detail` with the negotiated version, and `migrate` keeps the capability profile in `engine_target` alongside `engine` and `protocol`; its nested `plan`, `drift` and `diff` documents also use `engine_target`.

### `voyager trust`

**What it does.** Records trust for a project's `[project] schema_command` and committed `password_env` names in the user trust store (`~/.config/voyager/trusted.toml`). `--list` prints trusted projects and `--revoke` removes this project's entry.

**Usage:**

```text
voyager trust [OPTIONS]
```

**Options:**

| Flag | Meaning |
| :--- | :--- |
| `--dir <DIR>` | Project directory to inspect or trust (defaults to the current directory) |
| `--list` | List all trusted project entries; never prompts |
| `--revoke` | Remove trust for this project's `schema_command` and committed `password_env` variables; never prompts |
| `-f`, `--format text\|json` | Output format (overrides the target project's `[ui] format`; for `--list`, the current directory's) |

Run `voyager trust --help` for the complete list including global flags.

**Examples:**

```bash
voyager trust --yes
voyager trust --list
voyager trust --revoke
```

**Output formats.** Text prints a confirmation line (or `No trusted projects.`/`Revoked trust for ...`), including the allowed committed `password_env` names; JSON returns `{trusted: [...]}` for `--list` (each entry has `project_root`, redacted `command`, `sha256` and `password_env`), `{project_root, revoked}` for `--revoke`, or `{project_root, command, password_env, trusted, trust_store}` when granting trust, with the shared `warnings` array.

**Notes.** Granting trust asks for confirmation before writing the record. `--yes` answers that prompt; without it, a non-interactive run exits `2` with `NON_INTERACTIVE_PROMPT` and writes nothing. Answering no prints `Cancelled; no changes were made.` and exits `0`. `--list` and `--revoke` never prompt.

`voyager trust` records the `[project] schema_command` text, `voyager.toml` (or the `[tool.voyager]` table of `pyproject.toml`), `.voyager.local.toml` when and only when it defines `[project] schema_command` (independently of git tracking status or git availability, keeping digests identical across developer and gitless environments), and the in-project input files the command names or runs (shell-parsed arguments excluding output flags `-o` / `--output` / `--out` and shell redirection targets `>` / `>>` / `&>`, globs, `Makefile` / `justfile` for `make` / `gmake` / `just`, resolved `-m` modules for `python` / `uv run`, and scripts passed to `sh` / `bash`). Positional output filenames without `-o` or `>` remain bound as arguments, and changing other files that the command reads indirectly requires running `voyager trust` again. Files larger than 1 MiB and out-of-project or symlinked-outside targets cannot be trusted. The trust store is written atomically with mode `0600`.

## Commands

The commands below are listed in workflow order. Each section gives the command's purpose, usage synopsis, important options, examples, output formats and notes; run `voyager <cmd> --help` for the complete option list, including the global flags documented under [Output, colour and interactivity](#output-colour-and-interactivity).

### `voyager compile`

**What it does.** Compiles a Query Spec v1 JSON document to one or more target dialects. It accepts a bare spec or a spec vector envelope `{"spec": ...}` from a file, `-`, or piped stdin. It does not parse openCypher, ISO GQL or SQL/PGQ text; use the Rust or Python query builders for that.

**Usage:**

```text
voyager compile [OPTIONS] [INPUT]
```

**Options:**

| Flag | Meaning |
| :--- | :--- |
| `[INPUT]` | Query Spec v1 JSON file, `-` for stdin, or omit when piping stdin. A terminal stdin with no input exits `2`; empty piped stdin also exits `2` |
| `-d`, `--dialect <DIALECT[,...]>` | Target dialect or comma-separated list: `cypher` (default), `cypher_25`, `falkordb`, `age`, `iso_gql`, `sql_pgq`, `duck_pgq` |
| `-f`, `--format text\|json` | Output format; overrides `[ui] format` |
| `--show-params` | Text format only: print parameters as one JSON object on stderr |
| `--explain-optimizations` | Print applied AST optimization passes to stderr in text mode, or include them in JSON |
| `--graph-name <NAME>` | Graph name used by the SQL/PGQ and Apache AGE emitters (whitespace-trimmed; an empty value counts as unset) |
| `--engine <ENGINE>` | Engine profile for engine-specific compile guards: `postgres_pgq`, `duck_pgq`, `age`, `neo4j_community`, `neo4j_enterprise`, `memgraph`, `falkordb` |
| `--engine-version <VERSION>` | Server version for version-gated guards (`MAJOR.MINOR.PATCH`, optional leading `v`); requires `--engine` |
| `--optimize` | Run the AST optimiser at `standard`, overriding `[defaults] optimization_level` |
| `--no-optimize` | Disable AST optimisation (equivalent to `--optimization-level none`) |
| `--optimization-level none\|standard\|aggressive` | Optimiser level; `standard` is the default, `aggressive` adds dead-variable pruning |

Run `voyager compile --help` for the complete list.

**Examples:**

```bash
voyager compile query.spec.json --dialect iso_gql
cat query.spec.json | voyager compile - --dialect sql_pgq --format json
voyager compile query.spec.json --dialect cypher --show-params
voyager compile query.spec.json --dialect cypher,sql_pgq --format json
```

**Output formats.**

- Text (default) prints only the statement to stdout so the output can be piped to a database client. Warnings go to stderr. Parameters are omitted unless `--show-params` is passed; with it, one JSON object is printed on stderr (`Parameters: {...}`).
- JSON prints one object to stdout. For a single dialect it contains `statement`, `parameters`, `columns`, `contains_mutation`, `contains_destructive_mutation`, `mutation_clause`, `destructive_clause`, optional `envelope_unwrapped` when an envelope was unwrapped, optional `optimizations` with `--explain-optimizations`, and the shared `warnings` array. Example:

```json
{
  "statement": "MATCH (p:Person) RETURN p.name AS user_name",
  "parameters": {},
  "columns": [{ "name": "user_name", "alias": "user_name" }],
  "contains_mutation": false,
  "contains_destructive_mutation": false,
  "mutation_clause": null,
  "destructive_clause": null,
  "warnings": []
}
```

- With multiple dialects, text output prints one `-- [<dialect>]` section per dialect; JSON output is one object keyed by canonical dialect name (for example `{"cypher": {...}, "sql_pgq": {...}}`). A single dialect keeps the flat shape. A dialect listed twice (`--dialect cypher,cypher`) is de-duplicated in its original order and reported once in `warnings`. JSON mode never prints warning text to stderr, so stderr carries at most the single failure object when a command fails.

**Notes.**

- `--engine` guards are engine-specific: with `--engine memgraph` and `--dialect cypher`, a zoned time literal, an offset-less `localtime` outside `HH:MM:SS`/exactly 3 fractional digits/exactly 6 fractional digits, and a duration outside Memgraph's accepted grammar (optional day plus ordered hour/minute/second components, no year/month/week component, no fractional day with a time part, fraction only on the last time component) are refused with `UNSUPPORTED_FEATURE` naming Memgraph and the literal kind.
- With `--engine falkordb`, a `UNION`/`UNION ALL` anywhere inside a `CALL { ... }` subquery (including nested bodies and the Cypher 25 `CALL () { ... }` form) is refused with `UNSUPPORTED_FEATURE` naming FalkorDB, the minimum fixed version `4.22.6` and how to override (pass a known fixed version only if you have verified your server) when the server version is an affected C-engine release before 4.22.6 or is missing, unparseable, 5.x, 7.x or later, or otherwise unknown. `4.22.6 <= v < 5.0.0` on the 4.x line and 6.x releases (`6.0.0 <= v < 7.0.0`, the Rust engine) are allowed when the version is known, while 5.x and 7.x or later fail closed. Offline `compile` has no server version, so that shape fails closed unless `--engine-version` names a fixed release (for example `--engine falkordb --engine-version 6.0.4`).
- `--engine-version` must be `MAJOR.MINOR.PATCH` ASCII digits with an optional leading `v` (an invalid format is `INVALID_INPUT`, exit `2`). It is accepted with any `--engine` and ignored by guards that do not depend on a server version. An unknown engine name is `INVALID_INPUT` (exit `2`). Leaving `--engine` unset keeps dialect output byte-identical.
- `--optimize` and `--no-optimize` conflict with each other and with `--optimization-level`; passing more than one is a usage error (exit `2`). `--no-optimize` is an explicit `none`; an unknown level name is a usage error.
- `exec` and `explain` accept `--engine` and `--engine-version` for `--spec` input and, over a Bolt or Redis connection, detect Memgraph or FalkorDB from the server product and pass the reported FalkorDB graph module version when `--engine` is omitted. With `--engine falkordb` and no `--engine-version`, they still connect and pass the version detected from the connection instead of refusing before connecting.

### `voyager exec`

**What it does.** Runs a raw query, a Query Spec document, or the JSON from `voyager compile --format json` against a resolved connection and streams rows as a table, JSON, JSONL or CSV.

**Usage:**

```text
voyager exec [OPTIONS] <QUERY|--file <FILE>|--spec <FILE>|--compiled <FILE>>
```

**Options:**

| Flag | Meaning |
| :--- | :--- |
| `[QUERY]` / `--file <FILE>` | Raw query text or file; `-` reads stdin |
| `--spec <FILE>` | Query Spec v1 JSON document, compiled with the profile/default dialect |
| `--compiled <FILE>` | JSON emitted by `voyager compile --format json`; `-` reads stdin |
| `--params <JSON>` / `--params-file <FILE>` | Query parameters as a JSON object or JSON file (`-` for stdin); work with every input mode |
| `--engine <ENGINE>`, `--engine-version <VERSION>` | Compile engine profile and version-gated guard version for `--spec` input |
| `-f`, `--format table\|json\|jsonl\|csv` | Output format; default `table` (or `json` when `[ui] format = "json"`) |
| `-o`, `--output <FILE>` | Write output atomically to a file instead of stdout |
| `--limit <N>` | Maximum rows to write (`0` disables the cap; default is `[defaults] limit`, 100) |
| `--all` | Disable the stdout row cap (conflicts with `--limit`) |
| `--timeout <DURATION>` | Execution timeout, for example `500ms`, `5s`, `2m`, or plain seconds |
| Connection and guardrail flags | `-p/--profile`, `--uri`, `--database`, `--graph-name`, `--dialect`, `--username`, `--password-env`, `--read-only`, `--allow-destructive` |

Run `voyager exec --help` for the complete list.

**Examples:**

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

**Output formats.**

- `--format table` (default) renders an aligned table after buffering up to the row cap. On a colour TTY it is fitted to the terminal width; see [Output, colour and interactivity](#output-colour-and-interactivity).
- `--format json` streams rows as they arrive. The document starts with `engine`, `protocol`, `columns` and `rows`, then ends with `row_count`, `truncated`, the shared `warnings` array and `column_types` as the last key. `column_types` has one datatype label per column, parallel to `columns`, inferred incrementally from every emitted non-null value. Labels are `int`, `float`, `decimal`, `bool`, `str`, `date`, `time`, `local_time`, `datetime`, `local_datetime`, `duration`, `point`, `bytes`, `list<T>` (or `list` for an empty or mixed list), `map`, `node`, `relationship`, `path`, `uuid`, `json`, `struct` or another declared metadata name, `a|b` for exactly two non-null types, `mixed` for more, and `unknown` when no type is available. Types come from declared protocol column metadata when present (PostgreSQL and Apache AGE, including zero-row results), otherwise from every non-null value in the returned rows; zero-row results without metadata report `unknown` per column (Apache AGE reports `agtype`). On PostgreSQL, a column with an unrecognised type OID keeps the exact server text as `str` (or a `list` of exact element text for an array of an unrecognised element type such as `bit[]`, `enum[]` or a custom element type) and shows the declared type name from `pg_catalog.format_type` (for example `bit`, `bit varying`, `bit[]` or the enum type name) when the lookup succeeds. Duplicate column names are disambiguated with numeric suffixes and reported in a warning.
- `--format jsonl` writes one JSON object per row.
- `--format csv` writes a header row followed by comma-separated values.

JSONL, CSV, the shell JSON format and `:export` do not include `column_types`.

Non-finite floats never become `null`: table and CSV print `NaN`, `Infinity` and `-Infinity`; JSON and JSONL use the Query Spec tag `{"$voyager_float": "NaN"}` (or `"Infinity"` / `"-Infinity"`) at every nesting depth, except a non-finite float inside a PostgreSQL SQL/PGQ map, where `jsonb_build_object` turns the value into a JSON string such as `"NaN"`. Emitters inline non-finite literals into the statement text, so `compile --format json` does not produce a tagged parameter for one; `exec --compiled` reads the tag in a compiled document's parameter map and restores the value. Dates and datetimes use ISO 8601 expanded years for years outside `0000..=9999` (`-0001-01-01`, `0000-01-01`, `+10000-01-01`) when the driver decodes the date type (Neo4j, Memgraph, FalkorDB and Apache AGE); PostgreSQL SQL/PGQ returns BC and 5-digit dates as server text unchanged (for example `0001-01-01 BC` or `10000-01-01`). CSV text cells that begin with `=`, `+`, `-`, `@`, a tab or a carriage return get a leading single quote so a spreadsheet does not evaluate that text cell as a formula; numeric and temporal cells keep their sign by design and are not neutralised (for example `-5` and `-0001-01-01`).

Rows stream as they arrive from Neo4j, Memgraph, PostgreSQL and Apache AGE; JSON, JSONL and CSV do not buffer the full result there. The FalkorDB driver parses a whole RESP reply before rows are written, so FalkorDB output is buffered in the driver and `--limit` bounds the output (and the rows encoded into it) rather than server memory. Stdout stops at `[defaults] limit` (100) rows by default: JSON sets `"truncated": true`, while table, JSONL and CSV print one coded `ROW_LIMIT_REACHED` warning to stderr. Use `--limit 0` or `--all` to read every row; `[defaults] limit = 0` also disables the cap. `--limit <N>` sets an explicit cap. The cap is separate from the wire fetch size: a large `--limit` reads further chunks at a clamped, engine-safe fetch size instead of asking the server for the whole cap at once, so any valid `--limit` works on every engine. On a colour TTY, table output is fitted to the terminal width: long headers and cells truncate with `…`, trailing columns are dropped with a `… N more columns` note when even one-cell columns do not fit, and a dim hint points at `--format json` or `--output <file>`. Piped output, `--non-interactive`, `NO_COLOR`/`--color never` output and JSON/JSONL/CSV keep full values byte for byte.

`--output <file>` / `-o` writes the same format to a file atomically (sibling temporary file then rename), preserves the existing file's permissions, refuses a read-only target, writes table output as a plain ASCII table, and is unlimited unless `--limit` is explicit. On an error or Ctrl-C the temporary file is discarded and the previous target is left untouched; stdout JSON is closed with `"truncated": true`, `"aborted": true` and the single JSON error object is written to stderr so the document stays valid without duplicating the error.

**Notes.**

- `exec` has exactly three mutually exclusive input modes; an ambiguous or empty invocation exits `2` instead of guessing. A positional `-` reads the raw query from stdin, exactly like `--file -`, and `explain` accepts it too. Only one input may consume stdin, so `exec - --params-file -` is a usage error.
- `--params` and `--params-file` work with every input mode. With `--spec` and `--compiled`, caller values are merged over the compiler's literal parameters (a spec's `["param", "name"]` is bound by `--params '{"name": value}'`). Any caller key in the reserved `$__v<n>` namespace (ASCII case-insensitive, so `__v0` and `__V0` alike) is refused with `INVALID_INPUT` (exit `2`) even when the compiled document does not use that name; rename the key.
- `--engine` selects the compile engine profile for `--spec` input; when it is omitted on a Bolt or Redis connection, a detected Memgraph or FalkorDB server product applies the matching compile guards before the statement opens, with the detected server version passed to the FalkorDB guard. With `--engine falkordb` and no `--engine-version`, `exec` still connects and uses the server version detected from the connection. On FalkorDB over Redis, the detected version is the FalkorDB graph module version (for example `6.0.4` from module `ver` `60004`) for every accepted FalkorDB URI form (`falkordb://`, `falkordbs://`, and the namespace-prefixed forms), not the Redis or Valkey server version, which stays in `ServerInfo.version` while the module version is `ServerInfo.module_version`; if the module version is unavailable the guard fails closed. The engine guards inspect only `--spec` input compiled by Voyager: raw positional/`--file` text and `--compiled` input are sent as written and are not AST-inspected.
- Connection resolution matches `introspect`: an explicit `--profile` / `-p`, then `VOYAGER_URI`, then project defaults in `voyager.toml`. `VOYAGER_PROFILE` and `[project] default_profile` work without `--profile` or `--uri`.
- A profile with `read_only = true` opens a wire-level read-only connection on Neo4j, Memgraph, PostgreSQL and Apache AGE, and uses `GRAPH.RO_QUERY` on Redis/FalkorDB, so writes are rejected by the server. Over the FalkorDB 4.x Bolt listener, which ignores Bolt `mode: "r"`, and on a Bolt connection whose server product is not positively recognised as Neo4j or Memgraph (including unrecognised or missing products), a read-only connection rejects mutating statements client-side with `READ_ONLY_VIOLATION` before sending them; the classifier is lexical, so identifiers spelled like mutation keywords are also refused. Pass `--read-only` to tighten a writable profile; it never loosens one. `read_only` is a guardrail, not a sandbox: use a least-privilege database role for isolation.
- On PostgreSQL, `COPY ... TO STDOUT` and `COPY ... FROM STDIN` streaming are unsupported and refused client-side on every connection with `UNSUPPORTED_FEATURE` (use `SELECT` to query rows); read-only connections also route queries through the extended protocol (`Parse`/`Bind`/`Execute`) and refuse `COPY ... FROM`, `COPY ... TO PROGRAM`, file-target `COPY`, and `DO` blocks in any top-level `;` segment because `DO` bodies can call functions with side effects. On every PostgreSQL and Apache AGE connection, a statement that ends inside a string literal, quoted identifier, block comment, or dollar-quoted string is refused client-side as `UNTERMINATED_QUERY_TEXT` (exit `2`), and the error names the construct and its byte offset; nothing is sent to the server.
- A `protected` profile lexes raw `exec` and `shell` statements using the target engine's syntax rules (PostgreSQL / Apache AGE SQL rules vs Cypher rules), refuses destructive clauses (including `DELETE`, `DETACH DELETE`, `REMOVE`, `DROP`, `TRUNCATE`, property erasure `SET x.p = null`, and replace-all `SET n = ...`, while keeping `SET n += ...` and non-null property assignments allowed), schema and admin statements, lexical errors and unknown statement kinds, allows non-destructive `CALL { ... }` and `CALL (vars) { ... }` subqueries whose bodies are scanned as statements (an empty `call { ... }`, one starting with `.`, or one starting with a `name:` map key is a map projection on the identifier `call`), `CYPHER <version>` prefixes, `PROFILE`, `LET`, `FILTER`, and `FOR`, treats `call` as an identifier or label after `.`, `:`, `,`, `(`, `[`, `=`, an operator, `AS`, or an expression word (`WITH`, `RETURN`, `WHERE`, `AND`, `OR`, `XOR`, `NOT`, `IN`, `IS`, `UNWIND`, `BY`, `WHEN`, `THEN`, `ELSE`, `CASE`, `SET`, `SKIP`, `LIMIT`), requires every procedure call anywhere in a Cypher statement (leading, after `YIELD`, after another `CALL`, inside `CALL` subqueries; including a keyword or backticked name) followed by `.` or `(` to be on the read-only procedure allowlist of its Cypher target (Neo4j, Memgraph, Relate, ISO GQL and generic Bolt; FalkorDB also allows its algorithm and metadata procedures), while PostgreSQL, PostgreSQL SQL/PGQ, Apache AGE outer SQL and `cypher()` bodies and DuckDB have no known read procedures (DuckDB keeps its own SQL read-statement allowlist) and target `unknown` takes the strictest SQL and Cypher reading, treats backticked names as quoted identifiers, classifies SQL `SELECT ... INTO` as a schema-creating write when a statement whose main verb is `SELECT` (including after `WITH`/CTEs and inside `EXPLAIN`) has any top-level `INTO` keyword that is not directly preceded by `AS` or `.` and is not part of `INSERT INTO`, `MERGE INTO` or `COPY ... INTO` (so `SELECT 1 AS into`, `SELECT t.into FROM t` and string literals stay reads), refused under protected and read-only checks, treats the keywords `AND`, `OR`, `XOR`, `NOT`, `IN`, `IS`, `AS`, `STARTS`, `ENDS`, `CONTAINS`, `ASC`, `DESC`, `ASCENDING` and `DESCENDING` not followed by `.` or `(` as identifiers on Cypher targets (and even before `.` or `(` on SQL targets), treats punctuation, operators and end of text after `CALL` as identifiers and fails closed on other shapes, splits SQL statements on PostgreSQL, Apache AGE and DuckDB into top-level `;` segments and takes the strictest segment class and the union of mutation, destructive, schema, `COPY` streaming, read-only-disallowed and lexical-error flags, inspects AGE `cypher()` bodies (dollar-quoted, single-quoted, `E'...'`, `U&'...'` with `UESCAPE`, and `N'...'`) and makes the outer verdict take the strictest class of the outer statement and each body (including `Procedure`, `Schema`, `Destructive` and `Unknown`), fails closed on a nested or bare dollar-quote tag inside an AGE `cypher()` body, without downgrading a body's class on an unknown target, and blocks destructive or metadata-less compiled input and destructive raw `explain --analyze`; pass `--allow-destructive` to lift that block for one invocation. Protected is a guardrail, not a sandbox: calls to the listed destructive or mutating PostgreSQL and Apache AGE catalog functions (such as `drop_graph`, `drop_label` or `lo_unlink`) inside a read are inspected and refused, while other unlisted function calls inside a read are not classified as destructive.
- `--timeout` is passed to the driver's execution timeout. Ctrl-C cancels the running query through the driver cancel handle, closes an in-progress JSON document, and exits `130`.
- Database errors carry `statement`, `hint` and `position` (`offset`, `line`, `column`) in JSON output. Text output prints the failing statement with a caret under the reported position. `--params` values are never printed, and credentials in statements are redacted.

### `voyager explain`

**What it does.** Prints an engine query plan using `EXPLAIN`/`PROFILE` on Cypher engines, `EXPLAIN (FORMAT JSON)`/`EXPLAIN (ANALYZE, FORMAT JSON)` on PostgreSQL and Apache AGE, and `GRAPH.EXPLAIN`/`GRAPH.PROFILE` on FalkorDB over Redis.

**Usage:**

```text
voyager explain [OPTIONS] <QUERY|--file <FILE>|--spec <FILE>|--compiled <FILE>>
```

**Options:**

| Flag | Meaning |
| :--- | :--- |
| Input and parameter flags | The same `[QUERY]`, `--file`, `--spec`, `--compiled`, `--params` and `--params-file` input modes as `exec` |
| `--analyze` | Print the plan with `PROFILE` / `EXPLAIN ANALYZE` / `GRAPH.PROFILE`; executes the statement |
| `-f`, `--format table\|json\|jsonl\|csv` | Plan output format |
| `-o`, `--output <FILE>` | Write the plan to a file atomically instead of stdout |
| `--timeout <DURATION>` | Execution timeout |
| `--engine <ENGINE>`, `--engine-version <VERSION>` | Compile engine profile and version for `--spec` input |
| Connection and guardrail flags | `-p/--profile`, `--uri`, `--database`, `--graph-name`, `--dialect`, `--username`, `--password-env`, `--read-only`, `--allow-destructive` |

Run `voyager explain --help` for the complete list.

**Examples:**

```bash
voyager explain -p local 'MATCH (p:Person) RETURN p.name'
cat query.cypher | voyager explain - -p local
voyager explain -p local --spec query.spec.json
voyager explain -p local --analyze 'MATCH (p:Person) RETURN p.name'
```

**Output formats.**

- Table prints the plan as plain text. CSV writes a `plan` header row followed by one quoted row per plan line.
- `--format json` returns one object with `engine`, `protocol`, `mode` (`explain` or `profile`), `statement`, `plan` and the shared `warnings` array. `--format jsonl` writes the same object without the `warnings` array.
- `plan` is always a JSON array: a structured engine plan is one plan object (Neo4j, PostgreSQL, Apache AGE, SQL/PGQ), Memgraph keeps its plan lines as strings, FalkorDB contributes its one text element, and an engine that returned no plan gives `[]`.

**Notes.**

- Neo4j and Memgraph use `EXPLAIN`, and `--analyze` uses `PROFILE`. PostgreSQL (including SQL/PGQ) and Apache AGE use `EXPLAIN (FORMAT JSON)`, and `--analyze` uses `EXPLAIN (ANALYZE, FORMAT JSON)`. FalkorDB over Redis uses `GRAPH.EXPLAIN`, and `--analyze` uses `GRAPH.PROFILE`. FalkorDB over Bolt has no plan-only `EXPLAIN`: `explain` without `--analyze` is refused with `UNSUPPORTED_FEATURE` and exits `5` (use the Redis URI for `GRAPH.EXPLAIN`); with `--analyze` it runs under the analyze governance below.
- Because `ANALYZE` executes the statement it fails closed: a raw statement on a protected profile is refused unless `--allow-destructive` is given, a read-only FalkorDB profile over Redis refuses raw `--analyze` (`GRAPH.PROFILE` has no read-only server-side mode; use `--compiled` with verified non-mutating metadata instead), and compiled input uses its mutation metadata, where unknown means mutating. Bolt `mode: "r"` and the PostgreSQL read-only transaction still reject hidden writes on Neo4j, Memgraph, PostgreSQL and Apache AGE; FalkorDB over Bolt ignores Bolt `mode: "r"`, and any Bolt server whose product is not positively recognised as Neo4j or Memgraph (including unrecognised or missing products) cannot be trusted to enforce it, so their read-only connections reject mutations client-side.
- `explain` honours `--timeout` and Ctrl-C on every engine. `--engine` and `--engine-version` behave as for `exec --spec`: when `--engine` is omitted on a Bolt or Redis connection, a detected Memgraph or FalkorDB product applies the matching compile guards with the detected version; `--engine falkordb` without `--engine-version` still connects and passes the detected module version; `--engine-version` must be `MAJOR.MINOR.PATCH` digits with an optional leading `v` and requires `--engine` (invalid formats exit `2`). Raw/`--file`/`--compiled` text is not AST-inspected.

### `voyager shell`

**What it does.** Starts an interactive multi-engine REPL over the same connection flags, profiles, read-only guardrail and credential rules as `exec`. Statements run until a line ends with `;` outside strings and comments, and meta-commands provide schema inspection, formatting, transactions, export, history and session controls.

**Usage:**

```text
voyager shell [OPTIONS]
```

**Options:**

| Flag | Meaning |
| :--- | :--- |
| Connection flags | `-p/--profile`, `--uri`, `--database`, `--graph-name`, `--dialect`, `--username`, `--password-env`, `--env-file` |
| `--read-only`, `--allow-destructive` | The same guardrails as `exec` |
| `-f`, `--format table\|json\|jsonl\|csv` | Initial result format (`table` by default; independent of `[ui] format`) |
| `--limit <N>` | Initial row cap (`0` disables it; `[defaults] limit = 0` also disables the cap) |
| `--timeout <DURATION>` | Per-query execution timeout |
| `--auto-refresh` | Enable automatic schema refresh after schema-changing statements |
| `--no-auto-refresh` | Disable automatic schema refresh (overrides `[shell] auto_refresh`) |
| `-q`, `--quiet` | Suppress the startup banner, table footer, one-time refresh hint and similar session chrome; errors still print |

Run `voyager shell --help` for the complete list.

**Examples:**

```bash
voyager shell -p local
voyager shell --uri bolt://neo4j@example:7687 --password-env NEO4J_PASSWORD
voyager shell --auto-refresh -p local
```

**Output formats.** Table output is rendered interactively on a colour terminal with the compact cells and datatype row described under [Result display](#result-display); `:format json`, `jsonl` and `csv` select the shared encoders, and `:export` writes the last result in the current format (a plain ASCII table when the format is `table`). JSONL, CSV, the shell JSON format and `:export` do not include `column_types`. The shell result format comes from `-f/--format` (table unless changed with `:format`), not from `[ui] format`; `[ui] format = "json"` therefore does not disable the interactive table row, warnings or footer. `:format` updates the output writer immediately, so switching between JSON, table, JSONL and CSV mid-session changes rendering, warning output and the table footer for the next result.

#### Start a session

`shell` requires an interactive stdin and stdout: when either is piped it fails immediately with a usage error (exit `2`) that points at `voyager exec` for scripted work. The REPL is built with the default-on `shell` Cargo feature (reedline); a build with `--no-default-features` keeps the subcommand but exits with a coded error saying shell support was not compiled in.

The prompt has the form `voyager[<profile>:<engine>]`, where the engine is the detected product (`neo4j`, `memgraph`, `falkordb`, `postgres` or `age`, and `bolt` when a Bolt server reports an unrecognised product), with `[*]` while an explicit transaction is open and `[ro]` for a read-only session. On startup a dim two-line banner on stderr reports the version, engine, server version (for FalkorDB the graph module version and the server version, for example `falkordb 6.0.4 (server 8.10.2)`), singular-aware schema counts (labels, relationship types, property keys) and how to get help; `-q` suppresses that banner. When PostgreSQL SQL/PGQ introspection cannot run because the URI has no `?graph=<name>`, the banner reports `schema: n/a` with a one-line hint to pass `?graph=<name>` or `--graph-name`. The banner is written to stderr, never stdout, so JSON stdout stays parseable.

Statements are submitted when a line ends with `;` outside strings and comments; otherwise the editor keeps the whole statement in one multiline buffer, shows a `...` continuation prompt aligned under the primary prompt, and lets you edit earlier lines with the arrow keys. On terminals that support bracketed paste (`TERM` set and not `dumb`), pasted text, including multiple lines, is inserted as text and runs only when you submit it; otherwise a pasted newline is treated as Enter. Submit one top-level statement at a time: a buffer containing several statements is rejected with `EXECUTION_ERROR` instead of being split or merged. Raw statements run the same protected and read-only governance as `exec` before execution, including inside transactions, and `:explain --analyze` keeps the fail-closed check described for `voyager explain`.

An explicit transaction opened with `:begin` is shown by `[*]`; `:commit` commits it and `:rollback` rolls it back. Quitting with an open transaction warns first and then rolls it back. If a commit fails, the shell attempts a rollback and says whether the transaction was discarded, so a later `:rollback` does not silently target a transaction that is already gone. Meta-commands that take no argument reject trailing text with a usage error, and `:explain` only treats a whole `--analyze` token as the flag.

After each statement in table format a compact footer reports the row count, mutation counters for writes and, with `:timing on`, the elapsed time. The footer appears in table format even under `NO_COLOR` and is suppressed by `-q`, as is the startup banner; with `-q`, table format also prints no stderr `time:` line. Warnings are scoped to the result that produced them. Shell errors (including startup, env-file and connect failures) omit the redundant `shell:` prefix, keep `context.command` as `shell` in JSON failures, and do not print a second caret block when the server message already has one. Startup failures and connection warnings follow the CLI output format: `-f json` when passed, otherwise the project's `[ui] format` from the current directory, and other result formats keep the text error line. In a JSON session, startup warnings (history or schema introspection) are recorded in the first JSON result's `warnings` array; table, JSONL and CSV sessions print warnings to stderr. Database text is escaped before table and plain-text output, so control characters in a value, column name or server error cannot drive the terminal.

#### Editing keys

| Key | Action |
| :--- | :--- |
| `Enter` / `;` | Submit a meta-command or a complete statement (a line ending with `;` outside strings and comments). On a query line Enter accepts the highlighted entry when the explicit Tab completion menu is open and otherwise closes an automatic suggestion menu and submits or continues the statement. On a meta line the menu highlight always shows what Enter does: an argument menu for a command valid without an argument draws no selected item until Tab or an arrow key moves the highlight, so Enter on the empty argument submits the command and shows its state, while a command that requires an argument highlights its first suggestion and Enter accepts it (press Enter again to run it); an exact argument match submits as typed, and a partial argument accepts the highlighted match. Accepting a meta-command that takes arguments opens its argument suggestions immediately. |
| `...` | Keep an unfinished statement open in one multiline buffer with a `...` continuation prompt. |
| `Up` / `Down` | Move between the lines of an unfinished statement (earlier lines stay editable) and recall history only from its first or last line. |
| `Tab` | Open or cycle the completion menu and accept a sole match; typing never auto-inserts one. On a query line with the automatic `:`/`$` suggestion menu showing, Tab switches to the explicit Tab completion menu. Accepting a meta-command that takes arguments, including Tab on its exact name, also opens its argument suggestions immediately. A query-context menu closes when a typed character cannot continue the current token. |
| `Backspace` / `Delete` | Keep the meta-command menu open and re-filter it while the line is still a meta-command or argument prefix; after a deletion the dimmed inline hint stays suppressed until the line grows again. |
| `Right` / `End` | Accept the dimmed inline hint and move the cursor right; the meta-command menu follows the buffer. |
| `Esc` | Close the completion menu until the next edit. |
| `Ctrl-R` | Search history. |
| `Ctrl-C` | Cancel a running query, or clear the whole current input (closing and clearing any open completion menu first before printing `input cleared`). |
| `Ctrl-D` | Exit on an empty prompt; with text remaining, delete the character under the cursor. Because an unfinished statement stays in the editor, press Ctrl-C to discard it, then Ctrl-D. |
| `Left` | Close an open completion menu and move the cursor in the buffer. |
| `Ctrl-L` | Redraw the whole unfinished statement. |
| `Paste` | With bracketed paste (`TERM` set and not `dumb`), multiline paste is inserted as text and runs only when submitted; otherwise a pasted newline is submitted as Enter. Copy and paste use the terminal's own shortcuts. Bracketed paste and click-to-cursor markers are emitted only when `TERM` is set and not `dumb`. |

#### Completion

Query completion is context-aware: `(n:` offers node labels only, `-[r:` relationship types only, `n.` property keys, `$` the names set with `:params` that are valid bare identifiers, and keywords elsewhere; positional SQL/AGE placeholders are left alone. When the variable before the dot has positive labels in the same statement (for example `MATCH (n:Person) RETURN n.`, label expressions such as `(n:Person|Company)` and `n:(Person|Company)`, repeated bindings, or `WHERE n:Person OR n:Company`), `n.` completion offers the union of those labels' sampled properties; negated labels such as `WHERE NOT n:Company` or `n:!Company` are ignored, and an unlabeled or unknown variable, a `WITH ... AS n` rename, or an unrecognized label expression keeps the full property list.

Typing `:` or `$` in a statement opens the matching query-context menu without auto-inserting a sole match, and the menu closes on punctuation that cannot continue the current token (space, `)`, `}`, `,`, `;` and similar punctuation). Pressing Tab while that automatic menu is showing switches to the explicit Tab completion menu, so Tab, moving the selection and Enter inserts the chosen entry without submitting the statement. Suggestions never appear inside strings or comments, and Tab opens or cycles the completion menu anywhere and accepts a sole match; for example `:he<Tab>` on an empty prompt completes to `:help` (meta-command completion applies only when no statement is pending).

Typing `:` at the start of a line opens the meta-command menu with a one-line description for each command; it filters as you type and stays open on Backspace or Delete while the line is still a meta-command or argument prefix (it closes when `:` is deleted, Esc is pressed, or nothing matches). The menu follows the current buffer: every matching command is shown, including a single match (prefix or complete command) with its description, and nothing is shown when there are no matches. A sole match is offered in the menu or inline and is never auto-inserted while you type; only Tab accepts it. After a deletion the dimmed inline hint stays suppressed until the line grows again, while the menu list itself remains. Right and End accept the dimmed inline hint (history hints stay visibly dimmed when no menu is shown; reedline draws the menu row instead of the inline hint while a meta-command suggestion is shown), and the menu follows the new buffer. Esc closes the menu until the next edit. On a meta line the menu highlight always shows what Enter does.

An argument menu for a command that is valid without an argument (for example `:help `, `:timing `, `:format ` or `:auto-refresh `) draws no selected item until Tab or an arrow key moves the highlight, so Enter with the argument still empty submits the command and shows its current state. A command that requires an argument (for example `:describe `, `:export` or `:compile`) highlights its first suggestion, and Enter accepts it (press Enter again to run the accepted command). An argument that exactly matches an available value (such as `:describe Person` or `:format json`) submits as typed instead of being replaced by a longer prefix match, and bare `:describe` submits and prints its usage error. A partial argument such as `:format j` still accepts the highlighted match.

Meta-command arguments complete too (`:format ` lists `table`, `json`, `jsonl`, `csv`; `:timing `, `:auto-refresh ` and `:datatypes ` list `on`, `off`; `:expanded ` lists `auto`, `on`, `off`; `:describe ` lists labels and `:`-prefixed relationship types; `:help ` lists meta-command names). Exact matches are offered too (for example `:format json` lists `json` and `jsonl`), and nothing is suggested once the argument is followed by a space or another token. Accepting a meta-command that takes arguments by Tab or by Enter from the meta-command menu, including Tab on an exact command name such as `:describe`, leaves the trailing space and opens those argument suggestions right away (for example `:ti<Tab>` shows `on`/`off` and `:fo<Tab>` shows the four formats); commands without arguments such as `:labels` show no argument menu. Meta-command matching is case-sensitive like command parsing. A line starting with `:` that has no meta-command hint falls back to history hints, still with deletion suppression.

`:timing`, `:auto-refresh` and `:datatypes` accept `on`/`off` (and `true`/`false`/`1`/`0`) in any case; `:expanded` accepts `auto`, `on` or `off` (and `true`/`false`/`1`/`0`) in any case.

#### Meta-commands

`typing :` and completion share one table (`META_COMMANDS`). `:help` renders the commands grouped by section (Schema, Query, Transactions, Output, Session) plus a compact Editing key list, wrapped to the current terminal width (80 columns when unknown); narrow terminals put each usage on its own line above its wrapped description. `:help <command>` accepts the name with or without the leading `:` and an unknown name is an error. The table below matches `:help` and `META_COMMANDS` exactly; the `:q` and `:exit` aliases of `:quit` are accepted by parsing and history filtering.

| Group | Usage | Description |
| :--- | :--- | :--- |
| Schema | `:schema` | Print the cached live schema |
| Schema | `:labels` | List node labels |
| Schema | `:rels` | List relationship types |
| Schema | `:indexes` | List catalog indexes |
| Schema | `:auto-refresh [on\|off]` | Show or toggle automatic schema refresh |
| Schema | `:refresh` | Refresh schema autocomplete with bounded sampling |
| Schema | `:describe <label\|:REL_TYPE>` | Describe one label or relationship type from the cached schema |
| Query | `:params [<json>\|clear]` | Show, set or clear query parameters |
| Query | `:compile <file\|json>` | Compile a Query Spec document to the current dialect using detected engine guards |
| Query | `:explain [--analyze] [query]` | Explain the query (the last statement by default) |
| Query | `:limit [<n>\|0]` | Show or set the row cap (0 disables it) |
| Transactions | `:begin` | Open an explicit transaction (FalkorDB over Bolt refuses) |
| Transactions | `:commit` | Commit the open transaction |
| Transactions | `:rollback` | Roll back the open transaction |
| Output | `:format [table\|json\|jsonl\|csv]` | Show or set the result format |
| Output | `:timing [on\|off]` | Show or toggle per-query timing |
| Output | `:datatypes [on\|off]` | Show or toggle the datatype row in interactive tables |
| Output | `:export <file>` | Write the last result atomically to a file |
| Output | `:expanded [auto\|on\|off]` | Show or toggle the expanded vertical record view |
| Session | `:profile` | Show the active connection and settings |
| Session | `:help [command]` | Show this help or details for one command |
| Session | `:quit` | Leave the shell (rolls back an open transaction) |
| Session | `:history [text\|N]` | List numbered history entries or matching entries |
| Session | `:rerun <N>` | Load a history entry into the prompt for editing |

Argument notes:

- `:params [<json>|clear]` shows the current parameters when omitted, sets them from a JSON object, or clears them with `clear` or `{}`. Parameter names must be valid bare identifiers to be suggested after `$`.
- `:compile <file|json>` reads a Query Spec file path or inline Query Spec JSON, applies the connected-engine guards (detected Memgraph/FalkorDB product and FalkorDB graph module version, like `exec --spec`), and prints the compiled statement in the effective dialect; warnings go to stderr.
- `:explain [--analyze] [query]` explains the given query or the last statement when the query is omitted, with the same fail-closed `--analyze` governance as `explain`, and prints plan lines in the engine's order without sorting or deduplicating them.
- `:limit [<n>|0]` shows the row cap when omitted, sets it to a non-negative integer, and treats `0` as unlimited.
- `:format`, `:timing`, `:datatypes`, `:auto-refresh` and `:expanded` show their current state when omitted; invalid arguments are usage errors.
- `:begin` opens an explicit transaction and reports `transaction: open`; `:commit` reports the node/relationship counts and `:rollback` reports `transaction: rolled back`. `:begin` on FalkorDB over Bolt is refused with `UNSUPPORTED_FEATURE`. A failed commit reports whether the transaction was discarded and rolled back.
- `:auto-refresh on` on an engine whose introspection is unsupported warns once and stays off.
- `:help [command]` shows grouped usage or one command's usage, description, arguments and aliases.
- `:history` and `:rerun` are described under [History](#history).

`:limit` and `:format` share the row-cap and encoding rules of `exec`, including the `ROW_LIMIT_REACHED` warning when a result is truncated; buffered results are capped to the same limit, so `:limit 0` is the explicit way to keep every row. `:export` writes the last result atomically to a file in the current format and is subject to `:limit`; on failure the previous target is left untouched.

#### Result display

Interactive table cells are compact and fit the terminal: the first column is no longer bold, long cells end with `…` and a hint points at `:format json` or `:export` for the full values, `NULL` is dimmed and distinct from the string `"NULL"`, and nodes and relationships render as `(:Person {name: "Ada", …})` and `[:KNOWS {since: 2020}]`. Compact node cells prefer identifying properties (`name`, `title`, `id`, `key`, `email`) over property order when choosing the one property shown. Paths render as a directed chain such as `(:Person {name: "Ada", …})-[:KNOWS]->(:Person {…})`, folding the middle hops of paths longer than two hops into `…(+N hops)…` (or `hop` for one). Bytes render as `<0 bytes>` when empty and otherwise `<N bytes: deadbeef…>` with at most the first four bytes in hex, points as `point(x: 1.5, y: 2.0, srid: 4326)` (adding `z` for 3D), and lists and maps use spaced elements, unquoted plain-identifier map keys, and at most five entries followed by `… (+N)`. An empty result renders just the header and bottom border instead of a blank data row, followed by the usual `0 rows` footer.

Interactive table results also show a dimmed datatype row under the column headers when the terminal supports the interactive renderer. It is on by default; `:datatypes off` removes it (and restores the previous layout), and `[shell] datatypes = false` sets the startup default. Types come from the protocol column hints when PostgreSQL reports a declared type, so zero-row and all-`NULL` columns still show it; otherwise they are inferred from the non-null cell values. A column with an unrecognised PostgreSQL type OID keeps the server text and shows its declared type name when available (for example `bit`, `bit varying`, `bit[]` or an enum name), otherwise `str`. A column with two types shows `a|b`, three or more show `mixed`, and a column with no type information shows `unknown`; homogeneous lists show `list<T>`. Labels use `int`, `float`, `decimal`, `bool`, `str`, `date`, `time`, `local_time`, `datetime`, `local_datetime`, `duration`, `point`, `bytes`, `list`, `map`, `node`, `relationship`, `path` and the engine's own name for other values, shortened on narrow terminals (for example `local_datetime` to `local_dt`, `relationship` to `rel`). `int`, `float` and `decimal` columns are right-aligned, with `NULL` following the column's alignment, and numbers are printed raw without thousands separators. The datatype row counts in the column width calculation and column dropping, and columns are dropped only after trying the shortened labels.

Narrow terminals down to 5 columns are honoured (columns are dropped from the right with a `… N more columns` note); tabs in cells expand to spaces before width calculations. These rendering changes apply only to interactive table output on a colour terminal; `:export`, piped output and `NO_COLOR` output keep the shared renderer, piped/non-TTY `voyager exec` keeps the shared renderer (colour-TTY `exec` fits the width as described above), and the JSON/JSONL/CSV formats keep full values and their previous `time:` stderr timing line.

`:expanded [auto|on|off]` shows each row as a vertical record block headed by `─[ RECORD N ]` and padded with `─` to the terminal width, with one `column │ value` line per column reusing all compact interactive cell formatting (nodes, relationships, paths, bytes, points, lists and maps), and the datatype in parentheses when `:datatypes` is on. It is off by default; `auto` switches to records only when the table does not fit the terminal width, and every line is clipped to the terminal width; when a column label and type do not fit on one line, the value is shown indented on the next line, keeping that column's own unpadded label and type when they fit. A result with no rows keeps the normal header table in every mode. The record view applies only to interactive colour table output: `:export`, piped/non-TTY output, `NO_COLOR` sessions and JSON/JSONL/CSV output keep the shared renderer.

When `:timing` is on, the table footer reports `time: <client> ms (server: <server> ms)` when the server reports an execution time: Neo4j and other Bolt servers (`t_last` from PULL, else `t_first` from PULL or the RUN SUCCESS `t_first`), Memgraph (`PULL plan_execution_time`, converted to whole milliseconds by rounding down), and FalkorDB over Redis (`Query internal execution time`); a reported value below 1 ms prints `(server: <1 ms)`. A server that reports nothing, including PostgreSQL and Apache AGE whose summaries carry only client-measured elapsed time, prints `time: <client> ms`. With a non-table format, `:timing on` prints a client-only `time: <client> ms` line to stderr; table format never prints that stderr line, and `-q` suppresses the table footer too.

The table footer reports the row count and, when present, mutation counters: `nodes created`, `relationships created`, `properties set`, `labels added`, `labels removed`, `nodes deleted`, `relationships deleted`, `indexes added` and `constraints added`. Cypher and SQL keywords are highlighted according to the profile dialect; no SGR colour sequences are emitted when color is disabled (`NO_COLOR`, `CI` or `--color never`).

#### History

History is stored per profile and project root under the platform data directory (`$XDG_DATA_HOME/voyager` or `~/.local/share/voyager` on Linux and macOS, `%APPDATA%\voyager` on Windows), never inside the project. The history file is created with mode `0600` and keeps up to 1000 entries. Multiline statements are stored as one entry. Statements that look like they contain credentials are not recorded: a URI with userinfo, an assignment to a credential-looking key, or a `:params` document whose keys look secret. `:quit` and `:exit` are not recorded, and `:history` and `:rerun` are not recorded so running them leaves the history unchanged.

`:history [text|N]` lists each distinct statement once at its latest absolute history position, in chronological order: with no argument it lists every distinct entry, with `text` it lists entries containing that text (case-insensitive), and with a non-negative integer `N` it lists the last N distinct entries. It never changes the history, and the `:history` line itself is not recorded.

`:rerun <N>` loads the history entry at absolute position N into the prompt for editing without executing it; entries hidden by `:history` dedupe also load, and multiline entries return with their newlines restored. Invalid or out-of-range numbers are usage errors, and `:rerun` itself is not recorded. History hints appear as dimmed inline completion when you type; after Backspace or Delete the hint stays suppressed until the line grows again. Right and End accept an inline hint, and on a line starting with `:` that has no meta-command hint, history hints still apply with the same deletion suppression.

#### Schema cache, `:describe` and automatic refresh

Schema autocomplete reads catalog labels, relationship types, constraints and indexes, then samples at most 100 entities per label or relationship type for property keys and endpoints: one sampling query per label and two per relationship type, each with `LIMIT 100`, run sequentially on connect and on `:refresh`. On a Memgraph server without catalog label/edge-type metadata commands it falls back to scanning labels and relationship types during schema refresh. Because property types and endpoints come from this bounded sample, a value the sample never observed is unknown.

`:describe <label>` and `:describe :<relationship-type>` print the facts present in the cached schema: properties with their types (or `?` when the cached schema has no type), the constraints and indexes that apply, counts of properties, constraints and indexes, and relationship endpoints when the cached schema knows them. The command reads only the cached schema without querying the graph. An unknown name is an error naming `:labels` or `:rels`; on engines without schema introspection the command says `:describe` is unavailable. Completion suggests labels and `:`-prefixed relationship types after `:describe `; exact label and `:REL_TYPE` matches are offered, and Enter submits an exact match as typed instead of replacing it with a longer-prefix suggestion (partial targets still accept the highlighted suggestion; bare `:describe` submits and prints a usage error, and `:describe ` highlights its first label or relationship type so Enter accepts it).

Automatic schema refresh is off by default. Enable it per session with `:auto-refresh on`, with `--auto-refresh`, or with `[shell] auto_refresh = true` in project configuration (`--no-auto-refresh` and `:auto-refresh off` override a configured value). It refreshes after a successful statement with `CREATE`, `MERGE`, `DROP` or `ALTER` in clause position outside strings and comments (including inside dollar-quoted Apache AGE `cypher()` bodies on PostgreSQL-protocol connections), or after result counters report labels, indexes, constraints, nodes or relationships created. Identifiers after `.`, aliases after `AS`, map keys before `:`, and quoted identifiers do not trigger a refresh; statements starting with `EXPLAIN` are skipped, while `PROFILE` still triggers because it executes. Inside an explicit transaction the refresh is deferred until `:commit` and dropped on `:rollback`; a short dim summary is printed when the schema counts change, and a failed refresh warns on stderr in every format. While automatic refresh is off, the first schema-changing statement prints a one-time hint pointing at `:refresh` and `:auto-refresh`; `-q` suppresses that hint, the schema summary and the auto-refresh warning while errors still print. When introspection is unsupported (detected from the error code, not the engine name), the schema is marked unavailable for the session: the banner reports `schema: n/a`, auto-refresh turns off with one explanatory warning (and `:auto-refresh on` warns once and stays off), and the off-state hint is not shown.

#### `[shell]` configuration keys

`[shell]` in `voyager.toml`, `.voyager.local.toml`, `pyproject.toml` `[tool.voyager.shell]` or the user config accepts two boolean keys; unknown keys are rejected like other sections:

| Key | Default | Meaning |
| :--- | :--- | :--- |
| `auto_refresh` | `false` | Refresh schema autocomplete after schema-changing statements, deferred inside an explicit transaction |
| `datatypes` | `true` | Show the dimmed datatype row and numeric alignment in interactive tables |

`voyager config show` prints the resolved values under `[shell]`, and `voyager shell --auto-refresh`/`--no-auto-refresh` override the configured `auto_refresh` for one session; `:datatypes off` overrides `datatypes` for the session.

### `voyager validate`

**What it does.** Validates a Query Spec v1 JSON document without emitting a statement. It accepts a bare spec or a spec vector envelope from a file, `-`, or piped stdin.

**Usage:**

```text
voyager validate [OPTIONS] [INPUT]
```

**Options:**

| Flag | Meaning |
| :--- | :--- |
| `[INPUT]` | Query Spec v1 JSON file, `-` for stdin, or omit when piping stdin |
| `--check-expected` | Compare compiled output or validation errors against a spec vector envelope's `expected` field |
| `-f`, `--format text\|json` | Output format (overrides `[ui] format`) |

Run `voyager validate --help` for the complete list.

**Examples:**

```bash
voyager validate query.spec.json
cat query.spec.json | voyager validate -
voyager validate vector.json --check-expected
```

**Output formats.** Text mode exits `0` silently when the document is valid. JSON mode prints `{"valid": true, "envelope_unwrapped": ..., "checked_expected": ...}` with the shared `warnings` array. A validation failure prints one line to stderr in the form `error: validate: <json-pointer>: <message> (<ERROR_CODE>)`, and exits `1` (for example `error: validate: /bogus: Unknown root key 'bogus' in query spec dictionary (INVALID_SPEC)`); a failure at the document root uses `<root>` in place of the JSON pointer. In JSON mode a failing command leaves stdout empty and writes one JSON error object to stderr.

**Notes.** `--check-expected` only applies to a spec vector envelope with an `expected` object; otherwise it is a usage error. `validate` performs structural and semantic validation, including the same builder checks as compilation, but never produces statement text.

### `voyager fmt`

**What it does.** Validates and canonically formats a Query Spec v1 JSON document (bare or envelope). It edits files in place by default, writes to stdout when reading from stdin or with `--stdout`, and can check formatting without modifying files.

**Usage:**

```text
voyager fmt [OPTIONS] [INPUT]
```

**Options:**

| Flag | Meaning |
| :--- | :--- |
| `[INPUT]` | Query Spec v1 JSON file, `-` for stdin, or omit when piping stdin |
| `--check` | Exit non-zero (`FMT_CHECK_FAILED`) without modifying files when formatting differs |
| `--stdout` | Write formatted JSON to stdout instead of modifying the input file in place; conflicts with `--check` |
| `-f`, `--format text\|json` | Output format (overrides `[ui] format`) |

Run `voyager fmt --help` for the complete list.

**Examples:**

```bash
voyager fmt query.spec.json                 # format in place (atomic rename)
voyager fmt query.spec.json --check         # exit 1 with FMT_CHECK_FAILED on a diff
cat query.spec.json | voyager fmt           # format piped stdin to stdout
voyager fmt query.spec.json --stdout --format json
```

**Output formats.** Text mode prints the formatted document when it is not written in place (stdin or `--stdout`) and prints nothing when a file is rewritten. JSON mode returns `{formatted, changed, path?, content?}` (with the shared `warnings` array); `content` is present whenever the formatted bytes were not written in place.

**Notes.** `fmt` validates the document first, then orders the twelve top-level Query Spec keys canonically while preserving pattern property map order (parameter numbering depends on it). In-place writes use a sibling temporary file plus rename and keep the original permissions; a read-only or unusable target fails with `INVALID_PATH` (exit `4`).

### `voyager introspect`

**What it does.** Reads a live database's labels, relationship types with their endpoints, properties, constraints and indexes and prints them as a text summary or JSON.

**Usage:**

```text
voyager introspect [OPTIONS]
```

**Options:**

| Flag | Meaning |
| :--- | :--- |
| Connection flags | `-p/--profile`, `--uri`, `--database`, `--graph-name`, `--dialect`, `--username`, `--password-env`, `--env-file` |
| `-f`, `--format text\|json` | Output format (overrides `[ui] format`) |
| `--sample-size <N>` | Maximum entities sampled per label or relationship type for property types and endpoints (`0` disables sampling; default is `[defaults] sample_size`, 1000) |

Run `voyager introspect --help` for the complete list.

**Examples:**

```bash
voyager introspect --uri bolt://localhost:7687 --username neo4j --password-env NEO4J_PASSWORD
voyager introspect --uri bolt://localhost:7688 --format json
voyager introspect --uri "falkordb://localhost:6379?graph=social"
voyager introspect --uri "postgresql://postgres@localhost:5456/voyager_graph?graph=social" --password-env PGPASSWORD
```

**Output formats.** `--format text` (the default) prints a summary: `engine`, optional `database`, `sample size`, `confidence` (`catalog` or `sampled`), `nodes`, `relationships` (with endpoints), `constraints`, `indexes`, and for SQL/PGQ a `physical` section listing elements. `--format json` prints `nodes`, `relationships`, `constraints`, `indexes` and `source` (engine, protocol, version, edition, database, sample size), with the shared `warnings` array. `nodes` and `relationships` have the shape of the Python `export_schema(models)` result, so a model export and a live database can be compared key by key. Keys a database cannot know are `null`: `model`, `description`, `attribute`, `has_default`, `constraints` (the `Field` value constraints) and a node's `relationship_attributes`.

How properties are filled in:

- `unique`: a single-property uniqueness or key constraint.
- `nullable`: `false` only with an existence (`NOT NULL`) or key constraint.
- `primary_key`: `true` only for a key constraint (Neo4j Enterprise node key, PostgreSQL primary key), otherwise `null`.
- `indexed` / `index_type`: a single-property index that does not back a constraint.
- `type`: a type constraint or declared column type if there is one, else the value types of at most `--sample-size` entities per label or relationship type: one type gives that type, mixed values give `ANY`, no values give `null`. Relationship endpoints are sampled the same way, except on PostgreSQL where the property graph declares them.

| Engine | Catalogs read |
| :--- | :--- |
| Neo4j 5.13+ | `db.labels()`, `db.relationshipTypes()`, `SHOW CONSTRAINTS`, `SHOW INDEXES`, `valueType()` |
| Memgraph | `SHOW CONSTRAINT INFO`, `SHOW INDEX INFO`, `valueType()`; labels from `SHOW NODE_LABELS INFO` when schema metadata is enabled, else a label scan |
| FalkorDB | `db.labels()`, `db.relationshipTypes()`, `db.indexes()`, `db.constraints()`, `typeOf()` (over Redis for the URI's graph; over the opt-in 4.x Bolt listener the same catalogs read the server's default graph) |
| PostgreSQL SQL/PGQ (experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build) | `pg_propgraph_*` catalogs plus the element tables' keys, `NOT NULL`, unique constraints and indexes; needs `?graph=<name>` |
| Apache AGE, DuckDB | Not supported (exit `5`) |

**Notes.** Neo4j Community Edition has no existence or key constraints, so every property there is reported nullable. Credentials work as for `doctor`, including the optional `--password-env`.

### `voyager migrate`

**What it does.** Plans, applies, validates, lints, downgrades and rolls back versioned schema migrations, manages migration locks and progress checkpoints, and reports live schema drift.

**Usage:**

```text
voyager migrate <COMMAND> [OPTIONS]
voyager migrate progress clear [OPTIONS]
```

**Subcommands:**

| Command | Purpose |
| :--- | :--- |
| `status` | Show applied revisions, pending revisions, and optional live schema drift |
| `plan` | Compute and print the compiled migration plan and plan hash without executing |
| `apply` | Apply pending forward migrations (or print DDL with `--dry-run`) |
| `downgrade` | Roll back applied migrations to a target revision (or 1 step / `base`) |
| `lint` | Lint migration files for ordering, missing downgrades, checksums, and engine compatibility |
| `validate` | Validate the migration chain, `voyager.sum` checksums, and optional live applied checksums |
| `drift` | Report schema drift between declared models (Schema Spec v1 JSON) and a live database |
| `unlock` | Release a stuck migration lease lock |
| `progress clear` | Clear recorded migration progress checkpoint(s) |

**Options:** the important options across subcommands are:

| Flag | Commands / meaning |
| :--- | :--- |
| `--migrations-dir <DIR>` (alias `--dir`) | `status`, `plan`, `apply`, `downgrade`, `lint`, `validate`: directory containing migration files and optional `voyager.sum` |
| `--to <REV>` | `plan`, `apply`, `downgrade`: target revision id (`base` for downgrade; `apply` defaults to head or `[migrations] default_target`, `downgrade` defaults to the parent of current head) |
| `--from <REV>`, `--direction <DIRECTION>` | `plan`: starting revision for offline planning and direction (`upgrade` or `downgrade`, default `upgrade`) |
| `--dry-run` | `apply`, `downgrade`: print the compiled plan without acquiring locks or executing DDL |
| `--plan-hash <HASH>` | `apply`, `downgrade`: require the computed SHA-256 plan hash to match |
| `--resume` | `apply`, `downgrade`: resume an interrupted or failed run from recorded step progress |
| `--read-only` / `--no-read-only` | `apply`, `downgrade`, `unlock`, `progress clear`: refuse all database changes or override a profile's `read_only = true` |
| `--protected` / `--no-protected`, `--allow-destructive` / `--no-allow-destructive`, `--allow-unsupported` / `--no-allow-unsupported` | `plan`, `apply`, `downgrade`: guardrail overrides |
| `--allow-destructive-steps <SPEC>` | `apply`, `downgrade`: approve individual destructive steps printed by `migrate plan` (`<REV>:<IDX>:<DIGEST12>`, repeatable) |
| `--lock-ttl <LOCK_TTL>` | `apply`, `downgrade`: lease lock TTL in seconds |
| `--schema <PATH>`, `--trust-schema-command`, `--sample-size <N>`, `--label-prefix <PREFIX>` | `status`, `drift`: declared schema input (`-` for stdin or `[project] schema_command` where applicable), one-command trust, drift sampling and label filter |
| `--check` | `status`, `drift`: exit non-zero when pending migrations, checksum/manifest/in-progress problems, or drift exist |
| `--allow-missing-sum` | `status`, `validate`: allow a missing `voyager.sum` manifest without failing the check |
| `--write-sum` | `validate`: write or refresh `voyager.sum` from the migration files on disk |
| `--no-db` | `validate`: skip live database checksum verification even when a URI/profile is configured |
| `--strict` | `lint`: fail on warnings as well as errors |
| `--owner <OWNER>` | `unlock`: release a lock only if held by this owner id |
| `--force` | `unlock`: force-release any active lock regardless of owner |
| `--revision <REVISION>` | `progress clear`: optional revision id to clear (all progress rows when omitted) |
| Connection flags | Every connected subcommand accepts the shared connection flags; `lint` accepts `-p/--profile` and `--dialect` for capability checks |

Run `voyager migrate <subcommand> --help` for the complete list of each subcommand's flags.

**Examples:**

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

**Output formats.** Every subcommand supports text and JSON (`-f/--format`); JSON reports use `engine`, `protocol` and `engine_target`, and nested `plan`, `drift` and `diff` documents also use `engine_target`. `migrate validate`, `migrate lint --strict`, `migrate status --check` and `migrate drift --check` failures keep their structured report under `context.report` in the JSON error object instead of printing it to stdout.

**Notes.** `downgrade`, `unlock --force` and `progress clear` ask for confirmation before changing the database; unlocking a lock held by `--owner` does not prompt. Answering no exits `0` with `Cancelled; no changes were made.`; `--yes` answers the prompt, and a non-interactive run without it fails with `NON_INTERACTIVE_PROMPT` (exit `2`). `migrate downgrade --dry-run` takes no lock and executes no DDL, so it never prompts. `--write-sum` writes `voyager.sum` atomically; a failed write leaves any previous checksum manifest untouched. `migrate drift` requires `--schema` or `[project] schema_command`; `migrate status` includes a drift check when either is available and otherwise reports migration status only.

### `voyager init`

**What it does.** Writes a starter `voyager.toml` with `[project]`, `[migrations]`, `[defaults]`, `[ui]`, `[codegen]` and a `[profiles.local]` example that reads its password from `VOYAGER_PASSWORD`; `--pyproject` writes `[tool.voyager]` into an existing or new `pyproject.toml` instead.

**Usage:**

```text
voyager init [OPTIONS]
```

**Options:**

| Flag | Meaning |
| :--- | :--- |
| `--dir <DIR>` | Target directory for the generated configuration (default `.`) |
| `--pyproject` | Write `[tool.voyager]` into `pyproject.toml` instead of creating `voyager.toml` |
| `--force` | Overwrite an existing configuration file without asking |
| `--name <NAME>` | Project name (defaults to the target directory name; `--dir .` uses the current directory) |
| `--dialect <DIALECT>` | Default query dialect (default `cypher`, same names as `compile`) |
| `--migrations-dir <DIR>` | Default migrations directory (default `migrations`) |
| `-f`, `--format text\|json` | Output format (overrides `[ui] format`) |

Run `voyager init --help` for the complete list.

**Examples:**

```bash
voyager init
voyager init --dir services/api --dialect falkordb
voyager init --pyproject --force
voyager init --name billing
```

**Output formats.** Text prints `Created <path>` and a tip to keep local secrets in `.voyager.local.toml`; JSON returns `{created, pyproject}` with the shared `warnings` array.

**Notes.** An existing configuration is overwritten only with `--force`, or after the overwrite prompt is answered yes (the global `--yes` answers the prompt yes). `--force` means "overwrite without asking" and is the flag to use in scripts. `--dialect` is validated before anything is written; an unknown name is a usage error (exit `2`). `--pyproject` refuses to proceed when a conflicting `voyager.toml` exists, and refuses to overwrite an existing `[tool.voyager]` unless `--force` is given. Both writes go through the shared atomic writer, so a failed or interrupted write leaves the previous file intact and a read-only target fails with `INVALID_PATH` (exit `4`). The starter file does not include a `[shell]` section; add one with `[shell] auto_refresh` or `[shell] datatypes` if needed.

### `voyager config`

**What it does.** Inspects resolved project configuration across all layers with secrets redacted. The only subcommand is `config show`.

**Usage:**

```text
voyager config show [OPTIONS]
```

**Options:**

| Flag | Meaning |
| :--- | :--- |
| `--dir <DIR>` | Directory to start upward project discovery from (defaults to the current directory) |
| Connection flags | `-p/--profile`, `--uri`, `--database`, `--graph-name`, `--dialect`, `--username`, `--password-env`, `--env-file` |
| `-f`, `--format text\|json` | Output format (overrides the target project's `[ui] format`) |

Run `voyager config show --help` for the complete list.

**Examples:**

```bash
voyager config show
voyager config show --profile prod --format json
voyager config show --dir services/api
```

**Output formats.** Text prints the project root, active profile, config sources, `[project]`, `[migrations]`, `[defaults]`, `[ui]`, `[shell]`, optional `[codegen]`, `[effective]` (URI with credentials redacted, dialect, read-only/protected/allow-destructive) and the configured profiles with secrets redacted. JSON returns the same resolved configuration and adds the shared `warnings` array; when a URI is present it adds `engine: null`, `protocol` and the resolved dialect because `config show` never handshakes. For a configured `[project] schema_command` it also reports `schema_command_trusted` and, in JSON, `schema_command_trust_status` (`trusted`, `untrusted` or `stale`) and `schema_command_stale_inputs` when stale.

**Notes.** `config show` never connects. It includes the resolved `[shell]` settings (`auto_refresh` and `datatypes`). `--password-env` acts as a per-invocation escape hatch for a committed profile's password variable without writing a trust record; it never prints the secret. A stale `schema_command` trust record produces a warning on stderr and marks the status stale rather than failing the command.

### `voyager doctor`

**What it does.** Prints facts about the current build, or checks a resolved database connection with a trivial ping round trip. It resolves the same profile, URI, database, graph name, dialect and credentials as `exec`, `introspect` and `migrate`, so it checks the target those commands would use.

**Usage:**

```text
voyager doctor [OPTIONS]
```

**Options:**

| Flag | Meaning |
| :--- | :--- |
| `--build-only` | Show build facts only, without resolving or checking a connection; unused connection flags are warned as ignored |
| Connection flags | `-p/--profile`, `--uri`, `--database`, `--graph-name`, `--dialect`, `--username`, `--password-env`, `--env-file` |
| `-f`, `--format text\|json` | Output format (overrides `[ui] format`) |

Run `voyager doctor --help` for the complete list.

**Examples:**

```bash
voyager doctor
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

**Output formats.**

Build facts (no connection target, or `--build-only`):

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

With `--build-only` the connection-check row says `skipped by --build-only` instead. `driver protocol features` lists the driver protocols compiled into this binary; builds can opt out with Cargo features (`--no-default-features` and then `bolt`, `postgres`, `redis` and/or `tls`). A URI for a protocol that is not compiled in fails the check with a message naming the missing feature; so does a TLS URI in a build without `tls`. In a project whose configuration fails to load, plain `doctor` with no explicit target prints the configuration error as a warning and still exits `0` with build facts; an explicit `--uri` or `--profile` keeps the configuration error fatal.

With a network connection target, `doctor` resolves the profile and flags, connects through `voyager-drivers`, sends a `ping`, and reports in text and JSON:

- the active profile, and in JSON output where the URI came from (`uri_source`: `flag`, `profile`, `env` or `env_file`);
- the endpoint, database and graph name;
- the engine product and the wire protocol, including the negotiated Bolt or RESP version (`protocol_detail` in JSON);
- the server version when the driver exposes it (Bolt server agent, PostgreSQL `server_version`, or Redis/FalkorDB version). On the FalkorDB 4.x Bolt listener this is the raw Neo4j compatibility agent, for example `Neo4j/5.13.0`, while `engine` is `falkordb`; on FalkorDB over Redis this stays the Redis/Valkey server version and `doctor` adds a `module version` text row and `module_version` JSON key when the FalkorDB graph module version is available (for example `6.0.4`);
- the resolved dialect (`cypher`, `falkordb`, `age`, `sql_pgq`, ...);
- the ping round-trip latency in milliseconds in text and `latency_ms` in JSON; for embedded DuckDB `doctor` does not open the database or ping it, so text output says `latency: not measured (embedded DuckDB)` and JSON reports `latency_ms: null`;
- `sql/pgq` / `pgq_supported` for PostgreSQL connections;
- `status: ok`.

**Notes.**

- Credentials are described under [Credentials and password environment variables](#credentials-and-password-environment-variables). `doctor` connects without authentication when no username and no password are given where the protocol permits it.
- Embedded DuckDB: `doctor --uri duckdb://...` reports the embedded engine without opening the database or sending a ping, reports the endpoint as the database path (or `:memory:`) instead of a network address, and emits the coded warning `DUCKPGQ_DDL_NOT_TRANSACTIONAL`: DuckPGQ property-graph `CREATE`, `ALTER` and `DROP PROPERTY GRAPH` are not transactional and `ROLLBACK` does not undo them. Voyager is tested against DuckDB 2.0.1 with the DuckPGQ community extension installed for that build (`INSTALL duckpgq FROM community;`); its `duckdb_extensions().extension_version` is an opaque build hash, not a semantic release. Voyager runs a single property-graph DDL statement with no bound parameters unprepared and refuses DuckPGQ graph names containing a single quote, double quote or backtick with `INVALID_INPUT` before any I/O; multi-statement strings containing property-graph DDL are executed as before (not guaranteed unprepared), so send property-graph DDL as its own statement. In `execute_bulk`, each executed batch whose parameters mapping is empty runs a single property-graph DDL statement unprepared; normal `BulkIngestionPlan` batches carry the `batch` key and so follow the previous path.
- DuckPGQ (the DuckDB extension) is the generally available SQL/PGQ target Voyager supports today; other databases such as Oracle Database 23ai ship SQL/PGQ (`GRAPH_TABLE`) but are not Voyager targets yet. PostgreSQL SQL/PGQ stays experimental and is tested against a PostgreSQL 19 Beta 1-3 build: no released PostgreSQL version has SQL/PGQ (it was reverted before PostgreSQL 19 GA and removed from master, and the PostgreSQL 20 development branch has no SQL/PGQ grammar). For PostgreSQL URIs, `doctor` reports `age` for `age://` URIs or PostgreSQL URIs carrying an AGE graph parameter; otherwise it probes `pg_catalog.pg_propgraph_element` to check SQL/PGQ support, reporting `sql_pgq` without warnings when supported or emitting the coded warning `POSTGRES_PGQ_UNSUPPORTED` (in both text stderr and `--format json`) when the server lacks SQL/PGQ.
- TLS URIs and parameters work as described under [TLS](#tls); the reported protocol ends in `over TLS` when the connection is encrypted.

### `voyager errors`

**What it does.** Looks up registered diagnostic codes offline. With no code it lists every registered code; with a code it prints that code's details. The registry is generated from `spec/diagnostics/registry.toml` into the published `voyager-ogm` crate, so `errors` works offline and from an installed binary.

**Usage:**

```text
voyager errors [OPTIONS] [CODE]
voyager errors --format json
```

**Options:**

| Flag | Meaning |
| :--- | :--- |
| `[CODE]` | Diagnostic code to inspect (for example `UNSUPPORTED_DIALECT`); lists all codes when omitted |
| `-f`, `--format text\|json` | Output format (overrides `[ui] format`) |

Run `voyager errors --help` for the complete list.

**Examples:**

```bash
voyager errors                    # table of every registered code
voyager errors FMT_CHECK_FAILED   # detail for one code
voyager errors --format json      # every entry with code, severity, cause, fix, example
```

**Output formats.** Text renders a table with columns `Code`, `Severity`, `Area`, `Cause` and `Summary`, or a `key: value` block for one code (`code`, `severity`, `area`, `cause_kind`, `raised_as`, `engines`, `summary`, `why`, `fix`, and optional `example`). JSON returns `{version, retired, count, diagnostics}` for the listing (each entry has `code`, `severity`, `area`, `cause_kind`, `raised_as`, `engines`, `rust`, `summary`, `why`, `fix`, `example`) or one entry object for a requested code, with the shared `warnings` array.

**Notes.** On a colour TTY, the listing and per-code tables fit the terminal width (see `voyager exec`); the truncation hint points at `--format json`. Unknown codes exit `2` with `INVALID_INPUT`.

### `voyager completions`

**What it does.** Generates a shell completion script for the `voyager` binary.

**Usage:**

```text
voyager completions <bash|zsh|fish|powershell>
```

**Options:**

| Argument | Meaning |
| :--- | :--- |
| `<SHELL>` | Target shell: `bash`, `zsh`, `fish` or `powershell` |

Run `voyager completions --help` for the complete list.

**Examples:**

```bash
voyager completions bash
voyager completions zsh
voyager completions fish
voyager completions powershell
```

**Output formats.** The script is written to stdout as plain text; there is no JSON format.

**Notes.** Completion scripts use the binary name `voyager`.

## Output, colour and interactivity

Global options apply to every subcommand (and may be placed after the subcommand):

| Option | Meaning |
| :--- | :--- |
| `--color auto\|always\|never` | Controls ANSI colour. `auto` enables colour only on a TTY and is turned off by `NO_COLOR`, `CI`, `--non-interactive`, or `[ui] color = false`. `always` is an explicit override of `NO_COLOR`, `CI` and `--non-interactive` for stderr text, but JSON payloads remain escape-free. `never` disables all sequences. Default `auto`. |
| `--non-interactive` | Disables prompts, spinners and auto colour (auto-enabled in CI or a non-TTY) |
| `--yes` / `-y` | Answers confirmation prompts without reading stdin; without it, a prompt in a non-interactive run exits `2` with `NON_INTERACTIVE_PROMPT`. JSON mode (`--format json`, or `[ui] format = "json"`) is always non-interactive, so a prompting command needs `--yes` there even on a TTY; a declined prompt is only possible in text mode and prints `Cancelled; no changes were made.` on stderr. |
| `--quiet` / `-q` | Suppresses warnings and informational diagnostics on stderr (JSON payloads still carry `warnings`); conflicts with `--verbose` |
| `--verbose` / `-v`, `-vv`, and `RUST_LOG` | Control stderr logging; `-v` is info and `-vv` is debug |
| `--env-file <PATH>` | Loads environment variables from an explicit `.env` file (opt-in only; see [Resolution order](#resolution-order)) |

On a TTY, `doctor`, `errors`, `trust --list` and `exec` tables use bordered Unicode tables. On a colour TTY, `errors` and `exec` tables are fitted to the terminal width with `…` truncation and a hint; piped output, `--non-interactive`, `NO_COLOR`/`--color never` output and JSON/JSONL/CSV keep full values byte for byte. `introspect`, `explain`, `migrate` and `config show` print plain text. Piped output keeps plain `key: value` and columnar lines. Spinners appear only on an interactive stderr and never in JSON mode, and the spinner line is cleared on errors, panics and Ctrl-C (exit `130`).

Interactive shell output has additional terminal-fitting behaviour described under [`voyager shell`](#voyager-shell); shell tables, compact cells and the datatype row apply only to interactive colour table output and never change `:export`, piped/non-TTY output, `NO_COLOR` output or JSON/JSONL/CSV.

`--format` is a per-subcommand option (not a global flag), so place it after the subcommand: `voyager compile --format json`, not `voyager --format json compile`. A `[ui] format = "json"` setting in `voyager.toml` applies to every subcommand that supports JSON, including `doctor` and `validate`; pass `--format text` to opt out for one invocation.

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

`validate` succeeds silently and exits `0` in text mode, so it can run in CI pipelines without extra output. A validation failure prints one line to stderr in the form `error: <command>: <json-pointer>: <message> (<ERROR_CODE>)`, and exits `1`:

```text
error: validate: /bogus: Unknown root key 'bogus' in query spec dictionary (INVALID_SPEC)
```

A failure at the document root uses `<root>` in place of the JSON pointer.

In `--format json`, a failing command leaves stdout empty and writes exactly one JSON error object to stderr. The `migrate validate`, `migrate lint --strict`, `migrate status --check` and `migrate drift --check` failures keep their structured report under `context.report` instead of printing it to stdout. A mid-stream `exec` failure instead closes the open stdout document with `"truncated": true`, `"aborted": true` and writes the single error object only to stderr. Ctrl-C during a connect or handshake cancels promptly, exits `130`, and writes the JSON `CANCELLED` error object in JSON mode.

## MSRV

Rust **1.98.0** (the workspace `rust-version`).

## License

MIT OR Apache-2.0. See [LICENSE-MIT](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE-MIT) and [LICENSE-APACHE](https://github.com/tanishq-kumar/voyager/blob/main/LICENSE-APACHE).

- Repository: <https://github.com/tanishq-kumar/voyager>
- Changelog: <https://github.com/tanishq-kumar/voyager/blob/main/CHANGELOG.md>
