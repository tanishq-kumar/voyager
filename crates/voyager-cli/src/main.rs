//! Voyager OGM Command-Line Interface (`voyager`; release installs add the short alias `voy`).
//!
//! The CLI compiles and validates Query Spec v1 JSON documents with the Rust
//! consumer in [`voyager_ogm::spec`], diagnoses database connections through
//! [`voyager_drivers`], and prints a live database schema with
//! [`voyager_drivers::introspect`]. `compile`, `validate` and `fmt` consume Query
//! Spec JSON; `exec`, `explain` and `shell` run raw query text (and `exec` and
//! `explain` also accept a Query Spec or compiled JSON). The CLI does not
//! reimplement the spec consumer.

use std::collections::HashMap;
use std::env;
use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{CommandFactory as _, Parser, Subcommand, ValueEnum};
use clap_complete::Shell;
use serde_json::{Map, Value, json};

mod column_types;
mod config_cmd;
mod connection;
mod error;
mod errors_cmd;
mod exec_cmd;
mod logging;
mod migrate;
mod output;
mod schema_format;
mod table_fit;

use connection::{ConnectionArgs, resolve_optional_connection};
use error::{EXIT_SUCCESS, Failure};
use output::{CodedWarning, ColorChoice, OutputSettings, OutputWriter, StyleRole};
use voyager_drivers::introspect::{GraphSchema, IntrospectOptions};
#[cfg(feature = "shell")]
mod shell;

#[cfg(feature = "postgres")]
use voyager_drivers::introspect::{
    PGQ_UNSUPPORTED_WARNING_CODE, PgqSupport, pgq_unavailable_guidance, probe_pgq_support,
};
use voyager_drivers::uri::{DatabaseProtocol, ParsedUri};
use voyager_drivers::{ParamValue, literal_map_to_driver_params};
use voyager_ogm::Dialect;
use voyager_ogm::ast::LiteralValue;
use voyager_ogm::spec::{SpecCompileOptions, build_query, compile, compile_with_report};

const EXIT_HELP: &str = "\
Exit codes:
  0    Success
  1    Invalid spec or schema, or a failed check
  2    Usage or configuration error
  3    Database, timeout or guardrail failure
  4    File or path error
  5    Unsupported dialect, engine or feature
  130  Cancelled by Ctrl-C";

#[derive(Parser, Debug)]
#[command(
    name = "voyager",
    author = "Voyager OGM Team",
    version = env!("CARGO_PKG_VERSION"),
    about = "Compile and validate Voyager Query Spec documents, check database connections and introspect live schemas",
    long_about = "Compile and validate Voyager Query Spec documents, check database connections and introspect live schemas\n\n\
                  Compiles Query Spec v1 JSON documents to openCypher, Apache AGE, ISO GQL, SQL/PGQ or \
                  DuckPGQ, validates them without emitting a statement, checks database connections \
                  (including TLS), and prints a live database's graph schema. Spec vector envelopes \
                  ({\"spec\": ...}) are accepted alongside bare specs.",
    after_help = EXIT_HELP
)]
struct Cli {
    /// Load environment variables from an explicit .env file (opt-in only)
    #[arg(long, global = true, value_name = "PATH")]
    env_file: Option<PathBuf>,

    /// Increase diagnostic log verbosity on stderr (`-v` info, `-vv` debug)
    #[arg(short = 'v', long = "verbose", global = true, action = clap::ArgAction::Count)]
    verbose: u8,

    /// Suppress warnings and informational diagnostics on stderr
    #[arg(short = 'q', long = "quiet", global = true, conflicts_with = "verbose")]
    quiet: bool,

    /// Control ANSI color output (`auto`, `always`, `never`)
    #[arg(long, global = true, value_enum, default_value_t = ColorChoice::Auto)]
    color: ColorChoice,

    /// Disable interactive prompts and terminal spinners (auto-enabled in CI or non-TTY)
    #[arg(long, global = true)]
    non_interactive: bool,

    /// Automatically answer yes to confirmation prompts without waiting for input
    #[arg(short = 'y', long = "yes", global = true)]
    yes: bool,

    #[command(subcommand)]
    command: Commands,
}

/// Shell targets supported by `voyager completions`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum CompletionShell {
    Bash,
    Zsh,
    Fish,
    Powershell,
}

/// AST optimizer level accepted by `compile --optimization-level`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum OptimizationLevelArg {
    /// No optimization passes
    None,
    /// Constant folding, anonymous `*1..1` unrolling, node and edge property predicate pushdown within the owning MATCH for variables no earlier clause binds (never into an earlier clause or across OPTIONAL MATCH), pure pass-through `WITH` pushdown (typed comparison, literal-list IN and node-label atoms only, all-or-nothing, target MATCH has no remaining WHERE after predicate pushdown, refuses a CALL subquery or procedure CALL before the target), `EXISTS`/`COUNT` subquery predicate pushdown (inline scalar literals only; a body is rewritten only when every name it binds or mentions is fresh for the whole statement and not bound, projected, aliased or mentioned in any other clause, subquery or UNION branch) and boolean simplification (default)
    Standard,
    /// Standard passes plus dead-variable pruning
    Aggressive,
}

impl OptimizationLevelArg {
    const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Standard => "standard",
            Self::Aggressive => "aggressive",
        }
    }
}

impl CompletionShell {
    const fn to_clap_shell(self) -> Shell {
        match self {
            Self::Bash => Shell::Bash,
            Self::Zsh => Shell::Zsh,
            Self::Fish => Shell::Fish,
            Self::Powershell => Shell::PowerShell,
        }
    }
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Show build facts, or check a resolved database connection
    #[command(
        long_about = "Show build facts, or check a resolved database connection\n\n\
                      Resolves the same profile, URI, database, graph name, dialect and credentials \
                      as exec, introspect and migrate, so doctor checks the target those commands \
                      would use. Pass --build-only to print build facts without a connection check. \
                      Credentials are optional. With no username and no password, doctor connects \
                      without authentication: Bolt uses the `none` authentication scheme and Redis \
                      skips AUTH. PostgreSQL still requires a username. Put the username in the URI \
                      userinfo or pass --username, and read the password from an environment \
                      variable with --password-env. A password without a username is an error. \
                      JSON output reports the detected server product as `engine` and the wire \
                      protocol as `protocol`, with the negotiated version in `protocol_detail`. \
                      For an embedded DuckDB URI (`duckdb://...`), doctor does not open the database \
                      and reports the embedded engine with the coded warning \
                      `DUCKPGQ_DDL_NOT_TRANSACTIONAL` because DuckPGQ property-graph DDL is not \
                      transactional.",
        after_help = EXIT_HELP
    )]
    Doctor {
        #[command(flatten)]
        connection: ConnectionArgs,

        /// Show build facts only, without resolving or checking a connection
        #[arg(long)]
        build_only: bool,

        /// Output format (overrides `[ui] format`)
        #[arg(short, long, value_enum)]
        format: Option<OutputFormat>,
    },

    /// Print a live database's graph schema (labels, relationship types, properties, constraints, indexes)
    #[command(
        long_about = "Print a live database's graph schema (labels, relationship types, properties, constraints, indexes)\n\n\
                      Reads labels, relationship types with their endpoints, properties, constraints \
                      and indexes. The JSON format outputs `nodes`, `relationships`, `constraints`, \
                      `indexes` and `source`. Keys a database cannot know (model, attribute, \
                      description, has_default, constraints) are null. `source` reports the \
                      server product as `engine` and the wire protocol as `protocol`. Property \
                      value types and relationship endpoints come from a sample of at most \
                      --sample-size entities per label or relationship type, unless the engine \
                      declares them (PostgreSQL).\n\n\
                      Supported: Neo4j 5.13+ and Memgraph (bolt://), FalkorDB (redis:// or \
                      falkordb://, graph from the URI; the opt-in 4.x Bolt listener is detected \
                      from its handshake and reads the default graph), PostgreSQL SQL/PGQ \
                      (experimental; no released PostgreSQL version has SQL/PGQ; tested against \
                      a PostgreSQL 19 Beta 1-3 build) property graphs \
                      (postgresql://...?graph=<name>). Apache AGE, DuckDB, and PostgreSQL servers \
                      without SQL/PGQ exit with code 5.\n\n\
                      Credentials work as for doctor: URI userinfo or --username, and \
                      --password-env for the password.",
        after_help = EXIT_HELP
    )]
    Introspect {
        #[command(flatten)]
        connection: ConnectionArgs,

        /// Output format (overrides `[ui] format`)
        #[arg(short, long, value_enum)]
        format: Option<OutputFormat>,

        /// Maximum entities sampled per label or relationship type for property types and endpoints (0 disables sampling; default is `[defaults] sample_size`)
        #[arg(long, value_name = "N")]
        sample_size: Option<usize>,
    },

    /// Run a raw query, Query Spec, or compiled query and stream the rows
    #[command(
        long_about = "Run a raw query, Query Spec, or compiled query and stream the rows\n\n\
                      Choose exactly one input mode: a positional query string (or --file), a \
                      Query Spec v1 document with --spec (compiled with the project dialect), or \
                      the JSON emitted by `voyager compile -f json` with --compiled. --params and \
                      --params-file work with every input mode; with --spec and --compiled a caller \
                      value is merged over the compiler's literal parameters, and any key in the \
                      reserved `$__v<n>` namespace (any case) is refused. Text output defaults to a \
                      table; --format json streams rows as they arrive and includes `columns` plus a \
                      parallel `column_types` field emitted as the last key of the document, after \
                      `rows`, `row_count`, `truncated` and `warnings` (same labels as the shell \
                      datatype row: metadata for PostgreSQL/AGE columns (an unrecognised \
                      PostgreSQL type OID keeps the server text and shows its declared \
                      type name such as `bit` or an enum name), otherwise inferred \
                      incrementally from every emitted non-null value; empty results use metadata \
                      when available and `unknown` otherwise, or `agtype` for AGE). --format jsonl and \
                      csv stream rows as they arrive from Bolt and \
                      PostgreSQL, while FalkorDB buffers the whole RESP reply in the driver. \
                      Non-finite floats print as NaN, Infinity and -Infinity in table and CSV, and \
                      as the Query Spec tag {\"$voyager_float\": \"NaN\"} in JSON and JSONL at every \
                      nesting depth, except inside a PostgreSQL SQL/PGQ map where jsonb_build_object \
                      turns the value into a JSON string such as \"NaN\". CSV text cells that begin \
                      with =, +, -, @, a tab or a carriage return get a leading single quote so \
                      spreadsheet tools do not evaluate that text cell as a formula; numeric and \
                      temporal cells keep their sign and are not neutralised. Stdout stops at the \
                      project row cap \
                      (default `[defaults] limit`, 100): JSON adds `\"truncated\": true`, while \
                      table, jsonl and csv print one `ROW_LIMIT_REACHED` warning to stderr. \
                      --limit 0 or --all disables the cap, and a large --limit changes only the \
                      output cap, not the wire fetch size, which stays clamped to a safe engine \
                      maximum. On a colour TTY, table output fits the terminal width by \
                      truncating long headers and cells with an ellipsis, dropping trailing columns \
                      with a note when even one-cell columns do not fit, and printing a dim hint \
                      pointing at --format json or --output <file>; piped output, --non-interactive, \
                      NO_COLOR and color-disabled output, and JSON/JSONL/CSV keep full values byte \
                      for byte. -o writes a plain ASCII output to a file atomically without a cap \
                      unless --limit is explicit. On error \
                      or Ctrl-C the -o target is not replaced and stdout JSON closes with \
                      `truncated: true` and `aborted: true`, while the single error object is \
                      written to stderr without being duplicated on stdout.\n\n\
                      A profile's read_only guardrail uses wire-level read-only access mode on \
                      Neo4j, Memgraph, PostgreSQL and Apache AGE, and GRAPH.RO_QUERY on Redis/FalkorDB; \
                      over the FalkorDB Bolt listener, which ignores Bolt mode `r`, and on any Bolt \
                      server whose product is not positively recognised as Neo4j or Memgraph \
                      (including unrecognised or missing products), mutations and statements that \
                      cannot be proven read-only are rejected client-side before sending. --read-only can only \
                      tighten it. read_only is a guardrail, not a sandbox: use a least-privilege \
                      database role for isolation. protected profiles lex raw statements by the target engine's \
                      rules (SQL vs Cypher), refuse destructive clauses (including DELETE, DETACH \
                      DELETE, REMOVE, DROP, TRUNCATE, property erasure SET x.p = null, \
                      replace-all SET n = ..., SQL UPDATE or MERGE assignments whose right-hand \
                      side is not a plain non-null literal, SQL WITH data-writing CTE bodies \
                      (INSERT, UPDATE, DELETE or MERGE), or a DELETE, UPDATE or MERGE main \
                      verb (a plain INSERT main verb is a non-destructive write allowed under \
                      protected and refused under read-only), EXPLAIN ANALYZE of a write, and \
                      calls to listed destructive \
                      PostgreSQL or Apache AGE catalog functions such as drop_graph, drop_label \
                      or lo_unlink), schema and admin statements, lexical errors, and unknown \
                      statement kinds, allow CALL { ... } and \
                      CALL (vars) { ... } subqueries whose bodies are scanned as statements \
                      (an empty call { ... }, one starting with `.`, or one starting with a \
                      name: map key is a map projection on the identifier call), CYPHER \
                      <version> prefixes, PROFILE, LET, FILTER, and FOR when non-destructive, \
                      treat `call` as an identifier or label after `.`, `:`, `,`, `(`, `[`, `=`, \
                      an operator, `AS`, or an expression word (WITH, RETURN, WHERE, AND, OR, XOR, \
                      NOT, IN, IS, UNWIND, BY, WHEN, THEN, ELSE, CASE, SET, SKIP, LIMIT), require \
                      every procedure call anywhere in a Cypher statement (leading, after YIELD, \
                      after another CALL, inside CALL subqueries; including a keyword or \
                      backticked name) followed by `.` or `(` must be on the read-only procedure \
                      allowlist of its Cypher target (Neo4j, Memgraph, Relate, ISO GQL and \
                      generic Bolt; FalkorDB also allows its algorithm and metadata procedures); \
                      PostgreSQL, PostgreSQL SQL/PGQ, Apache AGE outer SQL and cypher() bodies, \
                      and DuckDB have no known read procedures (DuckDB keeps its own SQL \
                      read-statement allowlist), and unknown takes the strictest SQL and Cypher \
                      reading, treat backticked names as quoted identifiers and \
                      the \
                      keywords AND, OR, XOR, NOT, IN, IS, AS, STARTS, ENDS, CONTAINS, ASC, DESC, \
                      ASCENDING and DESCENDING not followed by `.` or `(` as identifiers on \
                      Cypher targets (and even before `.` or `(` on SQL targets), classify SQL \
                      SELECT ... INTO as a schema-creating write when a SELECT main verb \
                      (including after WITH/CTEs and inside EXPLAIN) has any top-level INTO \
                      keyword not directly preceded by AS or `.` and not part of INSERT INTO, \
                      MERGE INTO or COPY ... INTO (so SELECT 1 AS into and SELECT t.into FROM t \
                      stay reads), refused under protected and read-only profiles, treat \
                      punctuation, operators and end of text after CALL as identifiers and fail \
                      closed on other shapes, split SQL statements on PostgreSQL, Apache AGE and \
                      DuckDB into top-level `;` segments and make the verdict take the strictest \
                      segment class and the union of mutation, destructive, schema, COPY \
                      streaming, read-only-disallowed and lexical-error flags, inspect AGE \
                      cypher() bodies (dollar-quoted, single-quoted, E'...', U&'...' with \
                      UESCAPE, and N'...', including quoted and U& quoted function names) and \
                      make the outer verdict take the strictest class of the outer statement and \
                      each body (including Procedure, Schema, Destructive and Unknown), fail \
                      closed on a nested or bare dollar-quote tag inside an AGE cypher() body, \
                      never downgrade a body's class on an unknown target, and block destructive \
                      or metadata-less compiled \
                      statements; the catalog function list is defense in depth, and other function \
                      calls inside a read are not inspected, so protected is a guardrail, not a \
                      sandbox.\n\n\
                      --engine <name> selects the engine profile used to compile --spec input for \
                      engine-specific guards (postgres19, duckpgq, age, neo4j_community, \
                      neo4j_enterprise, memgraph, falkordb); when omitted on a Bolt or Redis \
                      connection, exec detects the server product and targets Memgraph or \
                      FalkorDB automatically and passes the detected server version. With \
                      --engine falkordb and no --engine-version, exec still connects and passes the \
                      version detected from the connection. --engine-version <x.y.z> supplies an \
                      explicit server version for version-gated guards in MAJOR.MINOR.PATCH digits \
                      with optional leading v (requires --engine; invalid formats exit 2). The \
                      engine guards inspect only --spec input compiled by Voyager: raw --query/\
                      --file text and --compiled input are sent as written and are not inspected.\n\n\
                      --timeout bounds the query, and Ctrl-C cancels it and exits 130.",
        after_help = EXIT_HELP
    )]
    Exec(exec_cmd::ExecArgs),

    /// Print a query plan with EXPLAIN or PROFILE
    #[command(
        long_about = "Print a query plan with EXPLAIN or PROFILE\n\n\
                      Accepts the same input modes and connection flags as exec. Neo4j and Memgraph \
                      use EXPLAIN, and --analyze uses PROFILE. PostgreSQL, Apache AGE and PostgreSQL \
                      19 use EXPLAIN (FORMAT JSON), and --analyze uses EXPLAIN (ANALYZE, FORMAT JSON). \
                      Because ANALYZE executes the statement it fails closed: a raw statement on a \
                      protected profile is refused unless --allow-destructive is given, a read-only \
                      FalkorDB profile over Redis refuses raw --analyze (GRAPH.PROFILE has no read-only \
                      mode), and compiled input uses its mutation flags (unknown means mutating). Bolt \
                      mode `r` and PostgreSQL read-only transactions still reject hidden writes on the \
                      other engines; FalkorDB over Bolt ignores Bolt mode `r`, and any Bolt server whose \
                      product is not positively recognised as Neo4j or Memgraph (including unrecognised \
                      or missing products) cannot be trusted to enforce it, so their read-only \
                      connections reject mutations client-side. FalkorDB over Redis uses GRAPH.EXPLAIN \
                      and --analyze uses GRAPH.PROFILE. FalkorDB over Bolt has no plan-only EXPLAIN: \
                      explain is refused with UNSUPPORTED_FEATURE unless --analyze is given, and \
                      --analyze still runs under the analyze governance. With \
                      --format json and jsonl, `plan` is always an array: a structured engine plan is one \
                      plan object (Neo4j, PostgreSQL, Apache AGE, SQL/PGQ), Memgraph keeps its plan \
                      lines as strings, and FalkorDB contributes its one text element; no plan \
                      is []. --engine <name> selects the engine profile used to compile --spec \
                      input for engine-specific guards; when omitted on a Bolt or Redis connection, \
                      explain detects the server product and targets Memgraph or FalkorDB \
                      automatically and passes the detected server version. With --engine falkordb \
                      and no --engine-version, explain still connects and passes the version detected \
                      from the connection; --engine-version <x.y.z> supplies an explicit version \
                      in MAJOR.MINOR.PATCH digits with optional leading v (requires --engine; \
                      invalid formats exit 2). The engine guards inspect only --spec input compiled by \
                      Voyager: raw --query/--file text and --compiled input are sent as written and \
                      are not inspected.",
        after_help = EXIT_HELP
    )]
    Explain(exec_cmd::ExplainArgs),

    /// Start an interactive multi-engine REPL with history, highlighting and schema autocomplete
    #[command(
        long_about = "Start an interactive multi-engine REPL with history, highlighting and schema autocomplete\n\n\
                      Connects with the same URI, profile and credential flags as exec, then reads \
                      statements until a line ends with `;` outside strings and comments; otherwise \
                      the whole statement stays in one multiline buffer with a `...` continuation \
                      prompt, earlier lines stay editable with the arrow keys (Up/Down recall history \
                      only from the first or last line of the statement), and on terminals that \
                      support bracketed paste (TERM set and not `dumb`) pasted multiline text runs \
                      only when submitted while copy and paste use the terminal's own shortcuts. \
                      Ctrl-C cancels a running query or clears the current input; Ctrl-D exits on an \
                      empty prompt and deletes the character under the cursor when text remains, so \
                      because an unfinished statement stays in the editor, press Ctrl-C to discard \
                      it, then Ctrl-D. History is stored per profile under the platform data \
                      directory (never in the project), with mode 0600, each statement is stored as \
                      one entry, and statements that look like they contain credentials are not \
                      recorded.\n\n\
                      Meta-commands: :schema :labels :rels :indexes :describe :profile :format :params \
                      :begin :commit :rollback :compile :explain :timing :datatypes :expanded :limit \
                      :auto-refresh :export :refresh :help :history :rerun :quit (aliases :q, :exit). Run :help inside the shell \
                      for grouped, \
                      width-aware usage or :help <command> for one command. Typing `:` or `$` \
                      offers context-aware suggestions (meta-commands with descriptions, labels \
                      after `(n:`, relationship types after `-[r:`, properties after `n.`, valid \
                      :params names after `$`, labels and `:`-prefixed relationship types after \
                      :describe, keywords elsewhere; :help lists command names) \
                      without auto-inserting a sole match; only Tab accepts one. A query-context \
                      menu closes when you type a character that cannot continue the token (space, \
                      `)`, `}`, `,`, `;` and similar punctuation). On a query line Tab switches an \
                      automatic menu to the explicit completion menu; Enter accepts a selection from \
                      that Tab menu and otherwise closes an automatic menu and submits or continues \
                      the statement. The meta-command menu shows every matching command including a single match with \
                      its description, stays open and re-filters on Backspace/Delete while the line \
                      remains a meta-command or argument prefix, and closes on Esc until the next \
                      edit. On a meta line the menu highlight always shows what Enter does. An \
                      argument menu for a command valid without an argument (such as :help or \
                      :timing) draws no selected item until Tab or an arrow key moves the highlight, \
                      so Enter on the empty argument submits the command and shows its state; a \
                      command that requires an argument (such as :describe) highlights its first \
                      suggestion and Enter accepts it (press Enter again to run it). An argument that \
                      exactly matches an available value (such as :describe Person or :format json) \
                      submits as typed instead of being replaced by a longer prefix, and bare \
                      :describe submits and prints its usage error; a partial argument like \
                      :format j accepts the highlighted match. Accepting a meta-command that takes \
                      arguments by Enter or Tab, including Tab on an exact command name such as \
                      :describe, opens its argument suggestions right away (for example :ti<Tab> \
                      shows on/off once :timing is accepted and :expanded shows auto/on/off). \
                      Right/End accept the inline hint, Tab opens \
                      or cycles the menu anywhere, exact matches are offered and nothing is offered \
                      after a completed meta argument followed by a space or another token or on \
                      positional placeholders, and suggestions stay out of strings \
                      and comments. Ctrl-C clears \
                      an open menu before printing `input cleared`. The prompt shows the detected \
                      engine (including `bolt` for an unrecognised Bolt product) plus `[*]` for an \
                      open transaction and `[ro]` for read-only sessions, and a two-line startup \
                      banner on stderr (suppressed by -q) reports the version, engine, server \
                      version (for FalkorDB the graph module version plus the server version) and \
                      singular-aware schema counts (or `schema: n/a`, with a `?graph=<name>` / \
                      `--graph-name` hint when PostgreSQL introspection lacks a graph); table \
                      output also prints a compact footer (suppressed by -q). \
                      --auto-refresh (or [shell] auto_refresh, or :auto-refresh on) \
                      refreshes schema autocomplete after schema-changing statements, deferred to \
                      :commit and dropped on :rollback inside a transaction. Interactive table \
                      cells show paths as directed chains with folded middle hops, bytes as a short \
                      hex preview (empty bytes as <0 bytes>), points as point(x: ..., y: ..., srid: ...), spaced lists and maps \
                      capped at five entries, and compact nodes that prefer identifying properties \
                      (name, title, id, key, email). Interactive table results show a dimmed \
                      datatype row and right-align numeric columns by \
                      default; :datatypes [on|off] or [shell] datatypes controls it, and :export, \
                      non-interactive output, JSON/JSONL/CSV and NO_COLOR keep the shared renderer. \
                      :describe <label|:REL_TYPE> prints the facts present in the cached schema: \
                      properties with their types (or `?` when the cached schema has no type for a \
                      property), the constraints and indexes that apply, relationship endpoints when \
                      the cached schema knows them, and entry counts; it reads only the cached schema \
                      without querying the graph (the cached schema samples at most 100 entities per \
                      label or relationship type: one sampling query per label and two per \
                      relationship type, each with LIMIT 100, run sequentially on connect and on \
                      :refresh, so property types or endpoints without an observation show `?` or \
                      empty); an unknown name is an error, and it reports that it is \
                      unavailable on engines without schema introspection. \
                      :expanded [auto|on|off] renders each row as a vertical record block headed by \
                      `─[ RECORD N ]─` with one column per line reusing the compact cell formatting \
                      (nodes, relationships, paths, bytes, points, lists and maps) and the datatype in \
                      parentheses when :datatypes is on; the default is off, auto uses records only when \
                      the table does not fit the terminal width, lines are clipped to the terminal width, \
                      a column label and type that do not fit put the value indented on the next line, \
                      and zero rows keep the normal header table; :export, non-interactive output, \
                      NO_COLOR and JSON/JSONL/CSV keep the shared renderer. :history [text|N] lists each distinct \
                      numbered history entry once at its latest position (containing text case-insensitively \
                      or the last N distinct entries) without changing the history, and :history itself is not \
                      recorded; :rerun <N> loads the entry at absolute history position N into the \
                      prompt for editing without executing it (entries hidden by :history dedupe \
                      also load), restoring multiline newlines and recording nothing. When :timing is on and the server \
                      reports an execution time (Neo4j and other Bolt servers: PULL t_last, else \
                      PULL or RUN SUCCESS t_first; Memgraph PULL plan_execution_time; \
                      FalkorDB over Redis statistics), the \
                      table footer shows `time: <client> ms (server: <server> ms)`, or `(server: <1 ms)` when \
                      the reported value is below 1 ms; a server that reports nothing, including PostgreSQL \
                      and Apache AGE, shows the client time only. \
                      :timing, :auto-refresh, :datatypes and :expanded arguments are case-insensitive and \
                      unsupported introspection keeps auto-refresh off with one warning. :compile \
                      applies the \
                      connected engine guards (detected Memgraph/FalkorDB product and FalkorDB \
                      graph module version) like exec --spec. Schema autocomplete reads catalog \
                      labels, relationship types, constraints and indexes, then samples at most 100 \
                      entities per label or relationship type for property keys and endpoints: one \
                      sampling query per label and two per relationship type, each with LIMIT 100, \
                      run sequentially on connect and on :refresh. When the variable's positive \
                      labels are known from node patterns or `n:Label` predicates in the current \
                      statement, `n.` property completion offers the union of those labels' sampled \
                      properties; negated labels are ignored and `WITH ... AS n` renames or \
                      unrecognized label expressions fall back to all sampled properties. On a \
                      Memgraph server without catalog label/edge-type metadata commands it falls \
                      back to scanning labels and relationship types during schema refresh.\n\n\
                      Shell requires an interactive terminal; with piped stdin or stdout it fails \
                      immediately with a usage error pointing at `voyager exec`. A build without the \
                      shell Cargo feature keeps the subcommand but reports that support is missing.",
        after_help = EXIT_HELP
    )]
    Shell(exec_cmd::ShellArgs),

    /// Compile a Query Spec v1 document to a dialect
    #[command(
        long_about = "Compile a Query Spec v1 document to a dialect\n\n\
                      Accepts a bare Query Spec v1 JSON object or a spec vector envelope \
                      ({\"spec\": ...}) from a file or `-` for stdin. Text format prints only the \
                      statement to stdout (use --show-params to print parameters to stderr); JSON \
                      format prints `statement`, `parameters`, `columns`, optional `warnings`, and \
                      `envelope_unwrapped` when an envelope was unwrapped. --engine <name> sets \
                      an engine profile for engine-specific compile guards (for example memgraph \
                      refuses zoned time literals, offset-less localtime shapes outside HH:MM:SS, \
                      exactly 3 or 6 fractional digits, and durations outside its optional day plus \
                      ordered hour/minute/second grammar with UNSUPPORTED_FEATURE; falkordb refuses \
                      a UNION inside a CALL { ... } subquery with UNSUPPORTED_FEATURE unless \
                      --engine-version names a fixed release such as 4.24.0 or 6.0.4, and refuses \
                      it without --engine-version because offline compilation has no server version); \
                      --engine-version <x.y.z> supplies the server version for version-gated guards \
                      in MAJOR.MINOR.PATCH digits with optional leading v and requires --engine \
                      (an invalid format exits 2); leaving --engine unset keeps dialect emission \
                      unchanged.",
        after_help = EXIT_HELP
    )]
    Compile {
        /// Query Spec v1 JSON file, `-` for stdin, or omit when piping stdin
        input: Option<String>,

        /// Target dialect or comma-separated list (cypher, cypher_25, falkordb, age, iso_gql, sql_pgq, duck_pgq)
        #[arg(short, long, value_name = "DIALECT[,...]")]
        dialect: Option<String>,

        /// Output format (overrides `[ui] format`)
        #[arg(short, long, value_enum)]
        format: Option<OutputFormat>,

        /// Print the parameters to stderr after the statement (text format only)
        #[arg(long)]
        show_params: bool,

        /// Print applied AST optimization passes (to stderr in text mode, or in JSON output)
        #[arg(long)]
        explain_optimizations: bool,

        /// Graph name used by the SQL/PGQ and Apache AGE emitters (whitespace-trimmed; empty means unset)
        #[arg(long)]
        graph_name: Option<String>,

        /// Target engine profile for engine-specific compile guards (postgres19, duckpgq, age, neo4j_community, neo4j_enterprise, memgraph, falkordb)
        #[arg(long, value_name = "ENGINE")]
        engine: Option<String>,

        /// Server version for version-gated engine guards in MAJOR.MINOR.PATCH digits with optional leading v (for example 4.24.0 or v6.0.4); requires --engine
        #[arg(long, value_name = "VERSION", requires = "engine")]
        engine_version: Option<String>,

        /// Run the AST optimiser at `standard`, overriding `[defaults] optimization_level`
        #[arg(long, conflicts_with_all = ["no_optimize", "optimization_level"])]
        optimize: bool,

        /// Disable AST optimisation (equivalent to `--optimization-level none`)
        #[arg(long, conflicts_with_all = ["optimize", "optimization_level"])]
        no_optimize: bool,

        /// Optimiser level: none, standard or aggressive
        #[arg(long, value_name = "LEVEL", value_enum, conflicts_with_all = ["optimize", "no_optimize"])]
        optimization_level: Option<OptimizationLevelArg>,
    },

    /// Validate a Query Spec v1 document without compiling output
    #[command(
        long_about = "Validate a Query Spec v1 document without compiling output\n\n\
                      Accepts a bare Query Spec v1 JSON object or a spec vector envelope \
                      ({\"spec\": ...}) from a file, `-`, or piped stdin. Exits 0 silently when \
                      valid in text mode; in JSON mode prints {\"valid\": true, ...}; on failure \
                      prints `error: validate: <json-pointer>: <message> (<CODE>)` to stderr (or structured JSON with \
                      --format json) and exits 1. Pass --check-expected on a spec vector envelope \
                      to compare compiled output or expected errors against `expected`.",
        after_help = EXIT_HELP
    )]
    Validate {
        /// Query Spec v1 JSON file, `-` for stdin, or omit when piping stdin
        input: Option<String>,

        /// Compare compiled output or validation errors against the vector's `expected` field
        #[arg(long)]
        check_expected: bool,

        /// Output format (overrides `[ui] format`)
        #[arg(short, long, value_enum)]
        format: Option<OutputFormat>,
    },

    /// Canonically format a Query Spec v1 JSON document (or check formatting with --check)
    #[command(
        long_about = "Canonically format a Query Spec v1 JSON document (or check formatting with --check)\n\n\
                      Validates and formats a bare Query Spec v1 JSON file or vector envelope \
                      canonically while preserving pattern property key order. Edits files in place \
                      by default, writes to stdout when reading from stdin or --stdout, and with \
                      --check exits non-zero (FMT_CHECK_FAILED) if formatting differs.",
        after_help = EXIT_HELP
    )]
    Fmt {
        /// Query Spec v1 JSON file, `-` for stdin, or omit when piping stdin
        input: Option<String>,

        /// Check formatting without modifying files (exits non-zero on differences)
        #[arg(long)]
        check: bool,

        /// Write formatted JSON to stdout instead of modifying the input file in place
        #[arg(long, conflicts_with = "check")]
        stdout: bool,

        /// Output format (overrides `[ui] format`)
        #[arg(short, long, value_enum)]
        format: Option<OutputFormat>,
    },

    /// Generate shell completion scripts
    #[command(after_help = EXIT_HELP)]
    Completions {
        /// Target shell
        #[arg(value_enum)]
        shell: CompletionShell,
    },

    /// Look up registered diagnostic codes offline (lists all codes when omitted)
    Errors(errors_cmd::ErrorsArgs),

    /// Manage versioned schema migrations and report live schema drift
    #[command(
        long_about = "Manage versioned schema migrations and report live schema drift\n\n\
                      `status`, `plan`, `apply`, `downgrade`, `lint` and `validate` accept \
                      `--migrations-dir` (visible alias `--dir`); `drift`, `unlock` and \
                      `progress clear` use the configured `[migrations] directory`.\n\n\
                      `downgrade`, `unlock --force` and `progress clear` ask for confirmation \
                      before changing the database. `--yes` answers that prompt; without it a \
                      non-interactive run fails with `NON_INTERACTIVE_PROMPT`.",
        after_help = EXIT_HELP
    )]
    Migrate(migrate::MigrateArgs),

    /// Initialize a starter voyager.toml (or [tool.voyager] in pyproject.toml)
    #[command(
        long_about = "Initialize a starter voyager.toml (or [tool.voyager] in pyproject.toml)\n\n\
                      The project name defaults to the target directory's name (`--dir .` uses \
                      the current directory). `--dialect` accepts the same dialect names as \
                      `compile`. `--force` overwrites an existing configuration without asking; \
                      `--yes` answers the overwrite prompt yes instead.",
        after_help = EXIT_HELP
    )]
    Init(config_cmd::InitArgs),

    /// Inspect resolved project configuration with secrets redacted
    #[command(after_help = EXIT_HELP)]
    Config(config_cmd::ConfigArgs),

    /// Manage trust for `[project] schema_command` and committed `password_env` variables
    #[command(
        long_about = "Manage trust for `[project] schema_command` and committed `password_env` variables\n\n\
                      Granting trust records the command and its in-project inputs in the user \
                      trust store. It asks for confirmation; `--yes` answers that prompt, and a \
                      non-interactive run without it fails with `NON_INTERACTIVE_PROMPT`. \
                      `--list` and `--revoke` never prompt.",
        after_help = EXIT_HELP
    )]
    Trust(config_cmd::TrustArgs),
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
enum OutputFormat {
    /// Human-readable text (compile: the statement; introspect: a schema summary)
    #[value(name = "text")]
    Text,
    /// JSON (compile: statement, parameters and columns; introspect: the schema)
    #[value(name = "json")]
    Json,
}

impl Commands {
    fn label(&self) -> String {
        match self {
            Self::Doctor { .. } => "doctor".to_string(),
            Self::Introspect { .. } => "introspect".to_string(),
            Self::Exec(_) => "exec".to_string(),
            Self::Explain(_) => "explain".to_string(),
            Self::Shell(_) => "shell".to_string(),
            Self::Compile { .. } => "compile".to_string(),
            Self::Validate { .. } => "validate".to_string(),
            Self::Fmt { .. } => "fmt".to_string(),
            Self::Completions { .. } => "completions".to_string(),
            Self::Errors(_) => "errors".to_string(),
            Self::Migrate(args) => args.label(),
            Self::Init(_) => "init".to_string(),
            Self::Config(args) => args.label().to_string(),
            Self::Trust(_) => "trust".to_string(),
        }
    }
}

impl Cli {
    fn cli_output_format(&self) -> Option<OutputFormat> {
        match &self.command {
            Commands::Doctor { format, .. }
            | Commands::Introspect { format, .. }
            | Commands::Compile { format, .. }
            | Commands::Validate { format, .. }
            | Commands::Fmt { format, .. } => *format,
            Commands::Exec(args) => args.output_format(),
            Commands::Explain(args) => args.output_format(),
            Commands::Shell(args) => args.output_format(),
            Commands::Errors(args) => args.format,
            Commands::Migrate(args) => args.output_format(),
            Commands::Init(args) => args.format,
            Commands::Config(args) => args.output_format(),
            Commands::Trust(args) => args.format,
            Commands::Completions { .. } => Some(OutputFormat::Text),
        }
    }
}

/// Validates the global `--env-file` once, before any subcommand runs.
fn validate_env_file(env_file: Option<&PathBuf>) -> Result<(), Failure> {
    let Some(path) = env_file else {
        return Ok(());
    };
    std::fs::read_to_string(path).map_err(|error| {
        Failure::new(
            voyager_ogm::ErrorCode::InvalidPath,
            format!("cannot read env file '{}': {error}", path.display()),
        )
    })?;
    voyager_ogm::config::parse_env_file(path)
        .map(|_| ())
        .map_err(|error| Failure::new(error.code(), error.to_string()))
}

fn resolve_ui_settings(env_file: Option<&PathBuf>) -> (OutputFormat, Option<bool>) {
    resolve_ui_settings_with(voyager_ogm::config::ConfigLoadOptions {
        env_file: env_file.cloned(),
        ..voyager_ogm::config::ConfigLoadOptions::default()
    })
}

fn resolve_ui_settings_with(
    options: voyager_ogm::config::ConfigLoadOptions,
) -> (OutputFormat, Option<bool>) {
    let cfg = voyager_ogm::config::load_project_config(&options).ok();
    let format = if cfg
        .as_ref()
        .is_some_and(|c| c.ui.format.eq_ignore_ascii_case("json"))
    {
        OutputFormat::Json
    } else {
        OutputFormat::Text
    };
    let cfg_color = cfg.map(|c| c.ui.color);
    (format, cfg_color)
}

/// The target project a command inspects, loaded with the same permissive options
/// the command itself uses so every valid target resolves its UI settings.
fn target_ui_options(cli: &Cli) -> voyager_ogm::config::ConfigLoadOptions {
    let mut options = voyager_ogm::config::ConfigLoadOptions::default();
    match &cli.command {
        Commands::Config(config_cmd::ConfigArgs {
            action:
                config_cmd::ConfigCommands::Show {
                    connection, dir, ..
                },
        }) => {
            options.start_dir = dir.clone();
            options.env_file = cli.env_file.clone();
            options.allow_outside_committed_paths = true;
            connection.apply_to(&mut options);
        }
        Commands::Trust(args) if !args.list => {
            options.start_dir = args.dir.clone();
            options.env_file = cli.env_file.clone();
            options.allow_untrusted_committed_env = true;
            options.allow_outside_committed_paths = true;
        }
        _ => {}
    }
    options
}

fn raw_args_request_json() -> bool {
    fn is_json(value: &str) -> bool {
        value.trim().eq_ignore_ascii_case("json")
    }

    let mut prev_short_f = false;
    let mut prev_long_format = false;
    for arg in env::args().skip(1) {
        if arg == "--" {
            break;
        }
        if prev_short_f || prev_long_format {
            if is_json(&arg) {
                return true;
            }
            prev_short_f = false;
            prev_long_format = false;
            continue;
        }
        if arg == "-f" {
            prev_short_f = true;
        } else if arg == "--format" {
            prev_long_format = true;
        } else if let Some(value) = arg.strip_prefix("--format=") {
            if is_json(value) {
                return true;
            }
        } else if let Some(value) = arg.strip_prefix("-f=") {
            if is_json(value) {
                return true;
            }
        } else if let Some(cluster) = arg.strip_prefix('-')
            && !cluster.is_empty()
            && !cluster.starts_with('-')
        {
            // Walk a combined short-flag cluster (`-qfjson`, `-qf json`) the way clap does.
            for (index, flag) in cluster.char_indices() {
                match flag {
                    'f' => {
                        let rest = &cluster[index + flag.len_utf8()..];
                        if let Some(value) = rest.strip_prefix('=') {
                            if is_json(value) {
                                return true;
                            }
                        } else if !rest.is_empty() {
                            // clap accepts the value attached to the short option.
                            if is_json(rest) {
                                return true;
                            }
                        } else {
                            prev_short_f = true;
                        }
                        break;
                    }
                    // `-d` takes a value, so the rest of the cluster is that value.
                    'd' => break,
                    _ => {}
                }
            }
        }
    }
    false
}

/// Recovers the active command path from raw arguments when clap could not parse them.
fn raw_args_command() -> Option<String> {
    let root = Cli::command();
    let mut current = &root;
    let mut path: Vec<String> = Vec::new();
    let mut expect_value = false;
    for arg in env::args().skip(1) {
        if expect_value {
            expect_value = false;
            continue;
        }
        if arg == "--" {
            break;
        }
        if let Some(body) = arg.strip_prefix("--") {
            let (name, value) = body.split_once('=').unwrap_or((body, ""));
            if let Some(argument) = current
                .get_arguments()
                .find(|argument| argument.get_long() == Some(name))
                && argument.get_action().takes_values()
                && value.is_empty()
            {
                expect_value = true;
            }
            continue;
        }
        if arg.starts_with('-') && arg != "-" {
            let cluster = &arg[1..];
            for (index, short) in cluster.char_indices() {
                let Some(argument) = current
                    .get_arguments()
                    .find(|argument| argument.get_short() == Some(short))
                else {
                    break;
                };
                if argument.get_action().takes_values() {
                    if cluster[index + short.len_utf8()..].is_empty() {
                        expect_value = true;
                    }
                    break;
                }
            }
            continue;
        }
        let Some(subcommand) = current.find_subcommand(arg.as_str()) else {
            break;
        };
        path.push(subcommand.get_name().to_string());
        current = subcommand;
    }
    (!path.is_empty()).then(|| path.join(" "))
}

fn raw_args_color_choice() -> ColorChoice {
    let mut prev = false;
    for arg in env::args() {
        if prev {
            match arg.to_ascii_lowercase().as_str() {
                "always" => return ColorChoice::Always,
                "never" => return ColorChoice::Never,
                _ => return ColorChoice::Auto,
            }
        }
        if arg == "--color" {
            prev = true;
        } else if let Some(val) = arg.strip_prefix("--color=") {
            return match val.to_ascii_lowercase().as_str() {
                "always" => ColorChoice::Always,
                "never" => ColorChoice::Never,
                _ => ColorChoice::Auto,
            };
        }
    }
    ColorChoice::Auto
}

/// Stack for the thread that runs the CLI.
///
/// Windows gives the process main thread 1 MiB, which is too small for clap's
/// command tree and the command futures in a debug build. Run everything on a
/// thread with the same stack size Linux and macOS give their main thread.
const CLI_THREAD_STACK_SIZE: usize = 8 * 1024 * 1024;

fn main() -> ExitCode {
    let handle = std::thread::Builder::new()
        .name("voyager".into())
        .stack_size(CLI_THREAD_STACK_SIZE)
        .spawn(run_main)
        .expect("failed to spawn the CLI thread");
    match handle.join() {
        Ok(code) => code,
        Err(payload) => std::panic::resume_unwind(payload),
    }
}

#[tokio::main]
async fn run_main() -> ExitCode {
    output::install_panic_hook();
    tokio::spawn(async move {
        loop {
            if tokio::signal::ctrl_c().await.is_err() {
                break;
            }
            if exec_cmd::request_active_cancel() {
                continue;
            }
            if exec_cmd::shell_active() {
                continue;
            }
            output::clear_spinner_and_exit_130();
        }
    });
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(err) => {
            if !err.use_stderr()
                || err.kind() == clap::error::ErrorKind::DisplayHelpOnMissingArgumentOrSubcommand
            {
                err.exit();
            }
            let (ui_format, cfg_color) = resolve_ui_settings(None);
            let wants_json = raw_args_request_json() || ui_format == OutputFormat::Json;
            let format = if wants_json {
                OutputFormat::Json
            } else {
                OutputFormat::Text
            };
            output::set_active_output_format(format);
            let settings = OutputSettings::resolve(
                format,
                raw_args_color_choice(),
                true,
                false,
                false,
                cfg_color,
            );
            let out = OutputWriter::new(settings);
            let command = raw_args_command().unwrap_or_else(|| "voyager".to_string());
            let failure = Failure::clap_usage(&err).with_default_command(command);
            out.emit_failure(&failure);
            return ExitCode::from(failure.exit_code());
        }
    };
    let (ui_format, cfg_color) = resolve_ui_settings_with(target_ui_options(&cli));
    let output_format = cli.cli_output_format().unwrap_or(ui_format);
    output::set_active_output_format(output_format);
    let settings = OutputSettings::resolve(
        output_format,
        cli.color,
        cli.non_interactive,
        cli.yes,
        cli.quiet,
        cfg_color,
    );
    let out = OutputWriter::new(settings);

    logging::init_cli_logging(
        cli.verbose,
        cli.quiet,
        out.settings().stderr_color,
        output_format == OutputFormat::Json,
    );

    let command = cli.command.label();
    let is_shell = matches!(&cli.command, Commands::Shell(_));
    if let Err(mut failure) = validate_env_file(cli.env_file.as_ref()) {
        failure = failure.with_default_command(command.as_str());
        if is_shell {
            failure.command = None;
        }
        out.emit_failure(&failure);
        return ExitCode::from(failure.exit_code());
    }

    match Box::pin(run(cli, &out)).await {
        Ok(()) => ExitCode::from(EXIT_SUCCESS),
        Err(mut failure) => {
            failure = failure.with_default_command(command);
            if is_shell {
                failure.command = None;
            }
            out.emit_failure(&failure);
            ExitCode::from(failure.exit_code())
        }
    }
}

async fn run(cli: Cli, out: &OutputWriter) -> Result<(), Failure> {
    let env_file = cli.env_file;
    match cli.command {
        Commands::Doctor {
            connection,
            build_only,
            format,
        } => {
            Box::pin(run_doctor(
                connection,
                build_only,
                env_file,
                format.unwrap_or(out.settings().format),
                out,
            ))
            .await
        }
        Commands::Introspect {
            connection,
            format,
            sample_size,
        } => {
            Box::pin(run_introspect(
                IntrospectRequest {
                    connection,
                    format: format.unwrap_or(out.settings().format),
                    sample_size,
                    env_file,
                },
                out,
            ))
            .await
        }
        Commands::Exec(args) => Box::pin(exec_cmd::run_exec(args, env_file, out)).await,
        Commands::Explain(args) => Box::pin(exec_cmd::run_explain(args, env_file, out)).await,
        Commands::Shell(args) => {
            #[cfg(feature = "shell")]
            {
                shell::run_shell(args, env_file, out).await
            }
            #[cfg(not(feature = "shell"))]
            {
                let _ = (args, env_file);
                Err(Failure::new(
                    voyager_ogm::ErrorCode::UnsupportedFeature,
                    "this build was compiled without shell support (enable the shell Cargo feature)",
                )
                .with_command("shell"))
            }
        }
        Commands::Compile {
            input,
            dialect,
            format,
            show_params,
            explain_optimizations,
            graph_name,
            engine,
            engine_version,
            optimize,
            no_optimize,
            optimization_level,
        } => run_compile(
            CompileRequest {
                input,
                dialect,
                format: format.unwrap_or(out.settings().format),
                show_params,
                explain_optimizations,
                graph_name,
                engine,
                engine_version,
                optimize_flag: if optimize {
                    Some(true)
                } else if no_optimize {
                    Some(false)
                } else {
                    None
                },
                // `--optimize` is an explicit `standard`, so it wins over a configured
                // `optimization_level`, and `--no-optimize` is an explicit `none`.
                optimization_level: if optimize {
                    Some("standard".to_string())
                } else if no_optimize {
                    Some("none".to_string())
                } else {
                    optimization_level.map(|level| level.as_str().to_string())
                },
                env_file,
            },
            out,
        ),
        Commands::Validate {
            input,
            check_expected,
            format,
        } => run_validate(
            input.as_deref(),
            check_expected,
            format.unwrap_or(out.settings().format),
            out,
        ),
        Commands::Fmt {
            input,
            check,
            stdout,
            format,
        } => run_fmt(
            input.as_deref(),
            check,
            stdout,
            format.unwrap_or(out.settings().format),
            out,
        ),
        Commands::Completions { shell } => run_completions(shell),
        Commands::Errors(args) => errors_cmd::run_errors(args, out),
        Commands::Migrate(args) => Box::pin(migrate::run_migrate(args, env_file, out)).await,
        Commands::Init(args) => config_cmd::run_init(args, out),
        Commands::Config(args) => config_cmd::run_config(args, env_file, out),
        Commands::Trust(args) => config_cmd::run_trust(args, env_file, out),
    }
}

fn run_completions(shell: CompletionShell) -> Result<(), Failure> {
    let mut cmd = Cli::command();
    let mut stdout = io::stdout().lock();
    clap_complete::generate(shell.to_clap_shell(), &mut cmd, "voyager", &mut stdout);
    Ok(())
}

struct CompileRequest {
    input: Option<String>,
    dialect: Option<String>,
    format: OutputFormat,
    show_params: bool,
    explain_optimizations: bool,
    graph_name: Option<String>,
    engine: Option<String>,
    engine_version: Option<String>,
    optimize_flag: Option<bool>,
    optimization_level: Option<String>,
    env_file: Option<PathBuf>,
}

fn parse_dialect_list(raw: &str, out: &OutputWriter) -> Result<Vec<Dialect>, Failure> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.is_empty() || parts.iter().any(|p| p.is_empty()) {
        return Err(Failure::new(
            voyager_ogm::ErrorCode::InvalidInput,
            format!("invalid dialect list '{raw}': dialect names cannot be empty"),
        )
        .with_command("compile")
        .with_context("dialect", Value::String(raw.to_string())));
    }
    let mut dialects = Vec::with_capacity(parts.len());
    let mut seen: Vec<&'static str> = Vec::new();
    for part in parts {
        let parsed: Dialect = part.parse().map_err(|error: voyager_ogm::Error| {
            Failure::new(voyager_ogm::ErrorCode::InvalidInput, error.to_string())
                .with_command("compile")
                .with_context("dialect", Value::String(part.to_string()))
                .with_context("reason", Value::String("unknown_dialect".to_string()))
        })?;
        let canonical = parsed.canonical_name();
        if seen.contains(&canonical) {
            out.warn(&format!(
                "dialect '{canonical}' was listed more than once; the duplicate was ignored"
            ));
            continue;
        }
        seen.push(canonical);
        dialects.push(parsed);
    }
    Ok(dialects)
}

fn compile_result_to_json(
    result: &voyager_ogm::spec::SpecCompileResult,
    report: Option<&voyager_ogm::OptimizationReport>,
    unwrapped: bool,
) -> Result<Value, Failure> {
    let parameters = parameters_to_json(&result.compiled.parameters)?;
    let mut document = Map::new();
    document.insert(
        "statement".to_string(),
        Value::String(result.compiled.statement.clone()),
    );
    document.insert("parameters".to_string(), parameters);
    let columns: Vec<Value> = result
        .compiled
        .columns
        .iter()
        .map(|column| {
            let mut value = Map::new();
            value.insert("name".to_string(), Value::String(column.name.clone()));
            value.insert("alias".to_string(), json_optional(&column.alias));
            Value::Object(value)
        })
        .collect();
    document.insert("columns".to_string(), Value::Array(columns));
    let optional_bool = |value: Option<bool>| value.map(Value::Bool).unwrap_or(Value::Null);
    document.insert(
        "contains_mutation".to_string(),
        optional_bool(result.compiled.contains_mutation),
    );
    document.insert(
        "contains_destructive_mutation".to_string(),
        optional_bool(result.compiled.contains_destructive_mutation),
    );
    document.insert(
        "mutation_clause".to_string(),
        json_optional(&result.compiled.mutation_clause),
    );
    document.insert(
        "destructive_clause".to_string(),
        json_optional(&result.compiled.destructive_clause),
    );
    if unwrapped {
        document.insert("envelope_unwrapped".to_string(), Value::Bool(true));
    }
    if let Some(opt) = report {
        document.insert(
            "optimizations".to_string(),
            json!({
                "level": format!("{:?}", opt.level).to_ascii_lowercase(),
                "changes": opt.changes,
            }),
        );
    }
    Ok(Value::Object(document))
}

fn emit_optimizations_text(
    out: &OutputWriter,
    dialect_label: Option<&str>,
    report: &voyager_ogm::OptimizationReport,
) {
    let level = format!("{:?}", report.level).to_ascii_lowercase();
    let header = match dialect_label {
        Some(d) => format!("Optimizations [{d}] ({level}):"),
        None => format!("Optimizations ({level}):"),
    };
    let mut err = io::stderr().lock();
    use std::io::Write as _;
    let styled_header = out.style_stderr(StyleRole::Heading, &header);
    if report.changes.is_empty() {
        let _ = writeln!(err, "{styled_header} none");
    } else {
        let _ = writeln!(err, "{styled_header}");
        for change in &report.changes {
            let _ = writeln!(err, "  - {change}");
        }
    }
}

fn run_compile(req: CompileRequest, out: &OutputWriter) -> Result<(), Failure> {
    let engine = req
        .engine
        .as_deref()
        .map(|raw| exec_cmd::parse_engine_target("compile", raw))
        .transpose()?;
    let engine_version = req.engine_version;
    if let Some(version) = engine_version.as_deref() {
        exec_cmd::validate_engine_version_arg("compile", version)?;
    }
    let cli_single_or_multi = req.dialect.clone();
    let cfg = voyager_ogm::config::load_project_config(&voyager_ogm::config::ConfigLoadOptions {
        env_file: req.env_file,
        optimize: req.optimize_flag,
        optimization_level: req.optimization_level.clone(),
        ..voyager_ogm::config::ConfigLoadOptions::default()
    })
    .map_err(|err| config_cmd::map_config_err("compile", err))?;
    for warning in &cfg.warnings {
        out.warn(warning);
    }

    let raw_dialect = cli_single_or_multi.unwrap_or_else(|| cfg.effective.dialect.clone());
    let dialects = parse_dialect_list(&raw_dialect, out)?;
    let optimize = cfg.effective.optimize;
    let optimization_level = cfg.effective.optimization_level;
    let format = req.format;
    let show_params = req.show_params;
    let explain_optimizations = req.explain_optimizations;
    let configured_graph = cfg
        .effective
        .graph_name
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let graph_name = req
        .graph_name
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .or(configured_graph);

    let (text, _) = read_optional_input(req.input.as_deref(), out.settings().stdin_tty)?;
    let parsed = parse_spec_input(&text)?;
    let options = SpecCompileOptions {
        graph_name,
        optimize,
        optimization_level,
        use_cache: !explain_optimizations,
        ..SpecCompileOptions::default()
    };

    if dialects.len() == 1 {
        let parsed_dialect = dialects[0].clone();
        let (result, report) = if explain_optimizations {
            if let Some(engine) = engine {
                compile_spec_value_with_engine(
                    &parsed.spec,
                    &parsed_dialect,
                    options.graph_name.clone(),
                    options.optimize,
                    &options.optimization_level,
                    true,
                    EngineSelection {
                        engine,
                        version: engine_version.as_deref(),
                    },
                )
            } else {
                compile_with_report(&parsed.spec, parsed_dialect.canonical_name(), &options)
            }
            .map_err(|error| {
                print_warnings(error.warnings(), out);
                Failure::invalid_with_hint(&error, parsed.missing_version_and_envelope)
                    .with_context(
                        "dialect",
                        Value::String(parsed_dialect.canonical_name().to_string()),
                    )
            })?
        } else {
            let res = if let Some(engine) = engine {
                compile_spec_value_with_engine(
                    &parsed.spec,
                    &parsed_dialect,
                    options.graph_name.clone(),
                    options.optimize,
                    &options.optimization_level,
                    false,
                    EngineSelection {
                        engine,
                        version: engine_version.as_deref(),
                    },
                )
                .map(|(result, _)| result)
            } else {
                compile(&parsed.spec, parsed_dialect.canonical_name(), &options)
            }
            .map_err(|error| {
                print_warnings(error.warnings(), out);
                Failure::invalid_with_hint(&error, parsed.missing_version_and_envelope)
                    .with_context(
                        "dialect",
                        Value::String(parsed_dialect.canonical_name().to_string()),
                    )
            })?;
            let empty_report = voyager_ogm::OptimizationReport::default();
            (res, empty_report)
        };

        print_warnings(&result.warnings, out);
        match format {
            OutputFormat::Text => {
                out.stdout_line(&result.compiled.statement);
                if show_params {
                    let parameters = parameters_to_json(&result.compiled.parameters)?;
                    let mut err = io::stderr().lock();
                    use std::io::Write as _;
                    let _ = writeln!(err, "Parameters: {}", render_json(&parameters));
                }
                if explain_optimizations {
                    emit_optimizations_text(out, None, &report);
                }
            }
            OutputFormat::Json => {
                let doc = compile_result_to_json(
                    &result,
                    explain_optimizations.then_some(&report),
                    parsed.unwrapped,
                )?;
                out.json(&doc);
            }
        }
        return Ok(());
    }

    let mut multi_results = Vec::with_capacity(dialects.len());
    for parsed_dialect in &dialects {
        let (result, report) = if let Some(engine) = engine {
            compile_spec_value_with_engine(
                &parsed.spec,
                parsed_dialect,
                options.graph_name.clone(),
                options.optimize,
                &options.optimization_level,
                explain_optimizations,
                EngineSelection {
                    engine,
                    version: engine_version.as_deref(),
                },
            )
            .map(|(result, report)| {
                if explain_optimizations {
                    (result, report)
                } else {
                    (result, voyager_ogm::OptimizationReport::default())
                }
            })
        } else if explain_optimizations {
            compile_with_report(&parsed.spec, parsed_dialect.canonical_name(), &options)
        } else {
            compile(&parsed.spec, parsed_dialect.canonical_name(), &options)
                .map(|r| (r, voyager_ogm::OptimizationReport::default()))
        }
        .map_err(|error| {
            print_warnings(error.warnings(), out);
            Failure::invalid_with_hint(&error, parsed.missing_version_and_envelope).with_context(
                "dialect",
                Value::String(parsed_dialect.canonical_name().to_string()),
            )
        })?;
        multi_results.push((parsed_dialect.canonical_name(), result, report));
    }

    match format {
        OutputFormat::Text => {
            for (idx, (dialect_name, result, report)) in multi_results.iter().enumerate() {
                if idx > 0 {
                    out.stdout_line("");
                }
                print_warnings(&result.warnings, out);
                let header = out.style_stdout(StyleRole::Heading, &format!("-- [{dialect_name}]"));
                out.stdout_line(&header);
                out.stdout_line(&result.compiled.statement);
                if show_params {
                    let parameters = parameters_to_json(&result.compiled.parameters)?;
                    let mut err = io::stderr().lock();
                    use std::io::Write as _;
                    let _ = writeln!(
                        err,
                        "Parameters [{dialect_name}]: {}",
                        render_json(&parameters)
                    );
                }
                if explain_optimizations {
                    emit_optimizations_text(out, Some(dialect_name), report);
                }
            }
        }
        OutputFormat::Json => {
            let mut root = Map::new();
            for (dialect_name, result, report) in &multi_results {
                print_warnings(&result.warnings, out);
                let entry = compile_result_to_json(
                    result,
                    explain_optimizations.then_some(report),
                    parsed.unwrapped,
                )?;
                root.insert((*dialect_name).to_string(), entry);
            }
            out.json(&Value::Object(root));
        }
    }
    Ok(())
}

pub(crate) struct EngineSelection<'a> {
    pub(crate) engine: voyager_ogm::schema_diff::EngineTarget,
    pub(crate) version: Option<&'a str>,
}

fn compile_spec_value_with_engine(
    spec: &Value,
    dialect: &Dialect,
    graph_name: Option<String>,
    optimize: bool,
    optimization_level: &str,
    collect_report: bool,
    engine: EngineSelection<'_>,
) -> Result<
    (
        voyager_ogm::spec::SpecCompileResult,
        voyager_ogm::OptimizationReport,
    ),
    voyager_ogm::spec::SpecError,
> {
    let options = SpecCompileOptions {
        graph_name,
        optimize,
        optimization_level: optimization_level.to_string(),
        use_cache: false,
        engine: Some(engine.engine),
        engine_version: engine.version.map(str::to_string),
    };
    let dialect_name = dialect.canonical_name();
    if collect_report {
        compile_with_report(spec, dialect_name, &options)
    } else {
        compile(spec, dialect_name, &options)
            .map(|result| (result, voyager_ogm::OptimizationReport::default()))
    }
}

fn validate_builder(builder: voyager_ogm::builder::QueryBuilder) -> Result<(), Failure> {
    builder
        .try_build()
        .map_err(|error| Failure::new(error.code(), format!("<root>: {error}")))?;
    Ok(())
}

fn validate_spec_value(spec: &Value, missing_version_and_envelope: bool) -> Result<(), Failure> {
    let builder = build_query(spec)
        .map_err(|error| Failure::invalid_with_hint(&error, missing_version_and_envelope))?;
    validate_builder(builder)
}

fn vector_dialect_api_name(key: &str) -> Result<&'static str, Failure> {
    match key.parse::<Dialect>() {
        Ok(parsed) if parsed.canonical_name() == key => Ok(parsed.canonical_name()),
        _ => Err(Failure::invalid_spec(format!(
            "<root>: unknown dialect '{key}' in vector 'expected'"
        ))),
    }
}

fn check_vector_expected(parsed: &ParsedSpecInput) -> Result<(), Failure> {
    let expected = parsed
        .envelope
        .as_ref()
        .and_then(|envelope| envelope.get("expected"))
        .and_then(Value::as_object)
        .ok_or_else(|| {
            Failure::invalid_spec(
                "<root>: --check-expected requires a spec vector envelope with an 'expected' object",
            )
        })?;

    if let Some(expected_error) = expected.get("error").and_then(Value::as_str) {
        let expected_path = expected.get("path").and_then(Value::as_str).unwrap_or("");
        match build_query(&parsed.spec) {
            Ok(builder) => match builder.try_build() {
                Ok(_) => {
                    return Err(Failure::invalid_spec(format!(
                        "<root>: expected {expected_error} at '{expected_path}', but spec validated successfully"
                    )));
                }
                Err(error) => {
                    let actual_code = error.code().to_string();
                    if actual_code != expected_error || !expected_path.is_empty() {
                        return Err(Failure::invalid_spec(format!(
                            "<root>: expected {expected_error} at '{expected_path}', got {actual_code} at ''"
                        )));
                    }
                }
            },
            Err(error) => {
                let actual_code = error.code().to_string();
                let actual_path = error.path().unwrap_or("");
                if actual_code != expected_error || actual_path != expected_path {
                    return Err(Failure::invalid_spec(format!(
                        "<root>: expected {expected_error} at '{expected_path}', got {actual_code} at '{actual_path}'"
                    )));
                }
            }
        }
        return Ok(());
    }

    validate_spec_value(&parsed.spec, parsed.missing_version_and_envelope)?;
    for (dialect_key, expected_entry) in expected {
        let api_dialect = vector_dialect_api_name(dialect_key)?;
        let options = SpecCompileOptions::default();
        if let Some(expected_error) = expected_entry.get("error").and_then(Value::as_str) {
            match compile(&parsed.spec, api_dialect, &options) {
                Ok(_) => {
                    return Err(Failure::invalid_spec(format!(
                        "<root>: {dialect_key}: expected error {expected_error}, but compilation succeeded"
                    )));
                }
                Err(error) => {
                    let actual_code = error.code().to_string();
                    if actual_code != expected_error {
                        return Err(Failure::invalid_spec(format!(
                            "<root>: {dialect_key}: expected error {expected_error}, got {actual_code}"
                        )));
                    }
                }
            }
            continue;
        }
        let result = compile(&parsed.spec, api_dialect, &options)
            .map_err(|error| Failure::invalid(&error))?;
        let actual_statement = Value::String(result.compiled.statement);
        if actual_statement != expected_entry["statement"] {
            return Err(Failure::invalid_spec(format!(
                "<root>: {dialect_key}: compiled statement does not match expected"
            )));
        }
        let actual_params = parameters_to_json(&result.compiled.parameters)?;
        if actual_params != expected_entry["parameters"] {
            return Err(Failure::invalid_spec(format!(
                "<root>: {dialect_key}: compiled parameters do not match expected"
            )));
        }
    }
    Ok(())
}

fn run_validate(
    input: Option<&str>,
    check_expected: bool,
    format: OutputFormat,
    out: &OutputWriter,
) -> Result<(), Failure> {
    let (text, _) = read_optional_input(input, out.settings().stdin_tty)?;
    let parsed = parse_spec_input(&text)?;

    if check_expected {
        check_vector_expected(&parsed)?;
    } else {
        validate_spec_value(&parsed.spec, parsed.missing_version_and_envelope)?;
    }

    if format == OutputFormat::Json {
        out.json(&json!({
            "valid": true,
            "envelope_unwrapped": parsed.unwrapped,
            "checked_expected": check_expected,
        }));
    }
    Ok(())
}

/// Orders top-level Query Spec keys canonically while keeping inner property maps in their
/// exact insertion order (`$__v0`, `$__v1`, ... parameter order depends on map key order).
fn canonical_spec_object(obj: &Map<String, Value>) -> Value {
    const KEY_ORDER: [&str; 12] = [
        "spec_version",
        "spec_revision",
        "matches",
        "where",
        "projections",
        "distinct",
        "order_by",
        "skip",
        "limit",
        "params",
        "mutations",
        "call",
    ];
    let mut ordered = Map::new();
    for key in KEY_ORDER {
        if let Some(val) = obj.get(key) {
            ordered.insert(key.to_string(), val.clone());
        }
    }
    for (k, v) in obj {
        if !ordered.contains_key(k) {
            ordered.insert(k.clone(), v.clone());
        }
    }
    Value::Object(ordered)
}

fn canonical_format_spec_text(parsed: &ParsedSpecInput) -> Result<String, Failure> {
    let formatted_value = if let Some(Value::Object(env_map)) = &parsed.envelope {
        let mut out_env = Map::new();
        for (k, v) in env_map {
            if k == "spec"
                && let Value::Object(spec_map) = v
            {
                out_env.insert(k.clone(), canonical_spec_object(spec_map));
            } else {
                out_env.insert(k.clone(), v.clone());
            }
        }
        Value::Object(out_env)
    } else if let Value::Object(spec_map) = &parsed.spec {
        canonical_spec_object(spec_map)
    } else {
        parsed.spec.clone()
    };

    let mut pretty = serde_json::to_string_pretty(&formatted_value).map_err(|error| {
        Failure::new(
            voyager_ogm::ErrorCode::IoError,
            format!("failed to serialize spec JSON: {error}"),
        )
    })?;
    pretty.push('\n');
    Ok(pretty)
}

fn run_fmt(
    input: Option<&str>,
    check: bool,
    to_stdout: bool,
    format: OutputFormat,
    out: &OutputWriter,
) -> Result<(), Failure> {
    let (text, path) = read_optional_input(input, out.settings().stdin_tty)?;
    let parsed = parse_spec_input(&text)?;
    validate_spec_value(&parsed.spec, parsed.missing_version_and_envelope)?;
    let canonical = canonical_format_spec_text(&parsed)?;
    let changed = text != canonical;

    if check {
        if changed {
            let target_label = path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "<stdin>".to_string());
            let msg = format!(
                "Query Spec document '{target_label}' is not canonically formatted; run `voyager fmt`"
            );
            return Err(Failure::new(voyager_ogm::ErrorCode::FmtCheckFailed, msg)
                .with_context("path", Value::String(target_label)));
        }
        if format == OutputFormat::Json {
            out.json(&json!({
                "formatted": true,
                "changed": false,
            }));
        }
        return Ok(());
    }

    let write_in_place = path.is_some() && !to_stdout;
    if write_in_place
        && changed
        && let Some(ref file_path) = path
    {
        write_file_atomic(file_path, canonical.as_bytes()).map_err(|error| {
            let code = match error.kind() {
                io::ErrorKind::NotFound
                | io::ErrorKind::NotADirectory
                | io::ErrorKind::IsADirectory
                | io::ErrorKind::PermissionDenied
                | io::ErrorKind::InvalidInput => voyager_ogm::ErrorCode::InvalidPath,
                _ => voyager_ogm::ErrorCode::IoError,
            };
            Failure::new(
                code,
                format!("cannot write '{}': {error}", file_path.display()),
            )
        })?;
    }

    match format {
        OutputFormat::Json => {
            let mut payload = json!({
                "formatted": true,
                "changed": changed,
            });
            if let Some(ref p) = path {
                payload["path"] = Value::String(p.display().to_string());
            }
            if !write_in_place {
                payload["content"] = Value::String(canonical);
            }
            out.json(&payload);
        }
        OutputFormat::Text => {
            if !write_in_place {
                out.stdout_str(&canonical);
            }
        }
    }
    Ok(())
}

/// Writes `bytes` through the shared atomic writer (sibling temporary file, fsync and rename),
/// resolving symlinks and preserving the original file's permissions.
fn write_file_atomic(path: &std::path::Path, bytes: &[u8]) -> io::Result<()> {
    voyager_ogm::config::write_file_atomic(path, bytes, None)
}

async fn run_doctor(
    connection: ConnectionArgs,
    build_only: bool,
    env_file: Option<PathBuf>,
    format: OutputFormat,
    out: &OutputWriter,
) -> Result<(), Failure> {
    if build_only {
        warn_ignored_doctor_flags(&connection, true, out);
        print_build_facts(format, out, "skipped by --build-only");
        return Ok(());
    }

    let target = match resolve_optional_connection("doctor", &connection, env_file, out) {
        Ok(target) => target,
        Err(failure)
            if connection.uri.is_none()
                && connection.profile.profile.is_none()
                && failure.error_code == voyager_ogm::ErrorCode::ConfigError =>
        {
            out.warn_coded("CONFIG_ERROR", &failure.message);
            warn_ignored_doctor_flags(&connection, false, out);
            print_build_facts(
                format,
                out,
                "skipped because project configuration failed to load",
            );
            return Ok(());
        }
        Err(failure) => return Err(failure),
    };

    let Some(target) = target else {
        warn_ignored_doctor_flags(&connection, false, out);
        print_build_facts(
            format,
            out,
            "skipped (no target configured; pass --uri or -p <PROFILE>, or use --build-only)",
        );
        return Ok(());
    };

    let report = {
        let _spin = out.spinner("Checking database connection...");
        exec_cmd::run_with_cancel("doctor", probe_connection(&target.parsed)).await?
    };
    print_connection_report(&target, &report, format, out);
    Ok(())
}

fn warn_ignored_doctor_flags(connection: &ConnectionArgs, build_only: bool, out: &OutputWriter) {
    if build_only {
        let mut flags = Vec::new();
        if connection.uri.is_some() {
            flags.push("--uri");
        }
        if connection.profile.profile.is_some() {
            flags.push("--profile");
        }
        if connection.username.is_some() {
            flags.push("--username");
        }
        if connection.password_env.is_some() {
            flags.push("--password-env");
        }
        if connection.database.is_some() {
            flags.push("--database");
        }
        if connection.graph_name.is_some() {
            flags.push("--graph-name");
        }
        if connection.dialect.is_some() {
            flags.push("--dialect");
        }
        if !flags.is_empty() {
            out.warn(&format!("{} ignored by --build-only", flags.join(", ")));
        }
        return;
    }
    if connection.username.is_some()
        || connection.password_env.is_some()
        || connection.database.is_some()
        || connection.graph_name.is_some()
        || connection.dialect.is_some()
    {
        out.warn(
            "--username, --password-env, --database, --graph-name and --dialect only apply to doctor --uri; ignoring them",
        );
    }
}

/// Parses `uri` and applies credentials resolved from CLI flags, env / `--env-file`, and config.
struct IntrospectRequest {
    connection: ConnectionArgs,
    format: OutputFormat,
    sample_size: Option<usize>,
    env_file: Option<PathBuf>,
}

async fn run_introspect(req: IntrospectRequest, out: &OutputWriter) -> Result<(), Failure> {
    let IntrospectRequest {
        connection,
        format,
        sample_size,
        env_file,
    } = req;
    let target = connection::resolve_connection("introspect", &connection, env_file, out)?;
    let options = IntrospectOptions {
        sample_size: sample_size.unwrap_or(target.cfg.defaults.sample_size),
    };
    let schema = {
        let _spin = out.spinner("Introspecting database schema...");
        exec_cmd::run_with_cancel("introspect", async {
            voyager_drivers::introspect(&target.parsed, &options)
                .await
                .map_err(|error| {
                    Failure::new(
                        error.code(),
                        voyager_drivers::introspect::describe_error(&error),
                    )
                    .with_command("introspect")
                })
        })
        .await?
    };
    match format {
        OutputFormat::Json => {
            let mut payload = schema.to_json_value();
            if let Some(source) = payload.get_mut("source").and_then(Value::as_object_mut) {
                source.insert(
                    "protocol".to_string(),
                    Value::String(exec_cmd::protocol_label(target.parsed.protocol).to_string()),
                );
            }
            out.json(&payload);
        }
        OutputFormat::Text => out.stdout_str(&render_schema_text(&schema)),
    }
    Ok(())
}

/// Renders a schema as an indented text summary.
pub(crate) fn render_schema_text(schema: &GraphSchema) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let source = &schema.source;
    let mut engine = source
        .engine
        .clone()
        .unwrap_or_else(|| "declared".to_string());
    if let Some(version) = &source.server_version {
        engine.push(' ');
        engine.push_str(version);
    }
    if let Some(edition) = &source.edition {
        let _ = write!(engine, " ({edition})");
    }
    let _ = writeln!(out, "engine: {engine}");
    if let Some(database) = &source.database {
        let _ = writeln!(out, "database: {database}");
    }
    if let Some(sample_size) = source.sample_size {
        let _ = writeln!(out, "sample size: {sample_size}");
    }
    let confidence = match schema.confidence {
        voyager_drivers::introspect::Confidence::Catalog => "catalog",
        voyager_drivers::introspect::Confidence::Sampled => "sampled",
    };
    let _ = writeln!(out, "confidence: {confidence}");

    let _ = writeln!(out, "\nnodes ({}):", schema.nodes.len());
    for node in &schema.nodes {
        let _ = writeln!(out, "  {}", node.name);
        for property in node.properties.values() {
            let _ = writeln!(out, "{}", schema_format::property_line(property, "    "));
        }
    }
    let _ = writeln!(out, "\nrelationships ({}):", schema.relationships.len());
    for rel in &schema.relationships {
        let side = |labels: &[String]| {
            if labels.is_empty() {
                "()".to_string()
            } else {
                format!("(:{})", labels.join("|"))
            }
        };
        let _ = writeln!(
            out,
            "  {}  {}-[:{}]->{}",
            rel.type_name,
            side(&rel.source_labels),
            rel.type_name,
            side(&rel.target_labels)
        );
        for property in rel.properties.values() {
            let _ = writeln!(out, "{}", schema_format::property_line(property, "    "));
        }
    }
    let _ = writeln!(out, "\nconstraints ({}):", schema.constraints.len());
    for constraint in &schema.constraints {
        let _ = writeln!(out, "{}", schema_format::constraint_line(constraint));
    }
    let _ = writeln!(out, "\nindexes ({}):", schema.indexes.len());
    for index in &schema.indexes {
        let _ = writeln!(out, "{}", schema_format::index_line(index));
    }
    if let Some(physical) = &schema.physical {
        let _ = writeln!(
            out,
            "\nphysical ({}, {} elements):",
            physical.graph,
            physical.elements.len()
        );
        for elem in &physical.elements {
            let kind = match elem.kind {
                voyager_drivers::introspect::PgqElementKind::Vertex => "vertex",
                voyager_drivers::introspect::PgqElementKind::Edge => "edge",
            };
            let table = elem.table.as_deref().unwrap_or("");
            let _ = writeln!(
                out,
                "  {kind} {} (table {table}, relid {}, labels [{}], key [{}])",
                elem.alias,
                elem.relid,
                elem.labels.join(", "),
                elem.key.join(", ")
            );
        }
    }
    out
}

fn print_build_facts(format: OutputFormat, out: &OutputWriter, skip_reason: &str) {
    let tls_summary = if voyager_drivers::TLS_AVAILABLE {
        "enabled (rustls; bolt+s, rediss, PostgreSQL sslmode)"
    } else {
        "not built (enable the `tls` Cargo feature)"
    };
    if format == OutputFormat::Json {
        let mut features = Vec::new();
        if cfg!(feature = "bolt") {
            features.push("bolt");
        }
        if cfg!(feature = "postgres") {
            features.push("postgres");
        }
        if cfg!(feature = "redis") {
            features.push("redis");
        }
        out.json(&json!({
            "version": env!("CARGO_PKG_VERSION"),
            "ogm_version": voyager_ogm::VERSION,
            "driver_protocol_features": features,
            "tls_enabled": voyager_drivers::TLS_AVAILABLE,
            "tls": tls_summary,
            "supported_dialects": voyager_ogm::SUPPORTED_QUERY_DIALECTS,
            "query_spec_version": voyager_ogm::spec::SPEC_VERSION,
            "query_spec_revision": voyager_ogm::spec::SPEC_REVISION,
            "checked": false,
            "skip_reason": skip_reason,
            "status": "ok",
        }));
        return;
    }

    let rows = vec![
        ("voyager", env!("CARGO_PKG_VERSION").to_string()),
        ("voyager-ogm", voyager_ogm::VERSION.to_string()),
        ("driver protocol features", enabled_driver_features()),
        ("TLS", tls_summary.to_string()),
        (
            "supported dialects",
            voyager_ogm::SUPPORTED_QUERY_DIALECTS.join(", "),
        ),
        (
            "query spec",
            format!(
                "v{} revision {}",
                voyager_ogm::spec::SPEC_VERSION,
                voyager_ogm::spec::SPEC_REVISION
            ),
        ),
        ("connection check", skip_reason.to_string()),
    ];
    out.kv_block(&rows);
}

fn enabled_driver_features() -> String {
    let mut features = Vec::new();
    if cfg!(feature = "bolt") {
        features.push("bolt");
    }
    if cfg!(feature = "postgres") {
        features.push("postgres");
    }
    if cfg!(feature = "redis") {
        features.push("redis");
    }
    if features.is_empty() {
        "(none)".to_string()
    } else {
        features.join(", ")
    }
}

struct ProbeReport {
    /// Server product detected from the handshake (`neo4j`, `memgraph`, ...).
    engine: String,
    /// Wire protocol label (`bolt`, `postgres`, `redis`, `duckdb`).
    protocol: &'static str,
    /// Negotiated protocol detail (for example `Bolt v5.26`).
    protocol_detail: String,
    server_version: Option<String>,
    module_version: Option<String>,
    latency: Option<Duration>,
    pgq_supported: Option<bool>,
    /// Non-fatal findings printed as `warning:` lines; the connection itself is healthy.
    warnings: Vec<CodedWarning>,
}

async fn probe_connection(parsed: &ParsedUri) -> Result<ProbeReport, Failure> {
    match parsed.protocol {
        DatabaseProtocol::Bolt => {
            #[cfg(feature = "bolt")]
            {
                probe_bolt(parsed).await
            }
            #[cfg(not(feature = "bolt"))]
            {
                Err(missing_feature(parsed))
            }
        }
        DatabaseProtocol::Postgres => {
            #[cfg(feature = "postgres")]
            {
                probe_postgres(parsed).await
            }
            #[cfg(not(feature = "postgres"))]
            {
                Err(missing_feature(parsed))
            }
        }
        DatabaseProtocol::Redis => {
            #[cfg(feature = "redis")]
            {
                probe_redis(parsed).await
            }
            #[cfg(not(feature = "redis"))]
            {
                Err(missing_feature(parsed))
            }
        }
        DatabaseProtocol::DuckDb => Ok(ProbeReport {
            engine: "duckdb".to_string(),
            protocol: "duckdb",
            protocol_detail: "DuckDB embedded (database not opened)".to_string(),
            server_version: None,
            module_version: None,
            latency: None,
            pgq_supported: None,
            warnings: vec![CodedWarning::coded(
                "DUCKPGQ_DDL_NOT_TRANSACTIONAL",
                "DuckDB is embedded and was not opened by the CLI; DuckPGQ property-graph DDL (CREATE, ALTER and DROP PROPERTY GRAPH) is not transactional and ROLLBACK does not undo it. Voyager runs a single property-graph DDL statement with no bound parameters unprepared, does not guarantee unprepared execution for multi-statement strings, and refuses graph names containing quote characters.",
            )],
        }),
    }
}

#[cfg(any(
    not(feature = "bolt"),
    not(feature = "postgres"),
    not(feature = "redis")
))]
fn missing_feature(parsed: &ParsedUri) -> Failure {
    Failure::new(
        voyager_ogm::ErrorCode::UnsupportedFeature,
        format!(
            "this build has no driver support for {} (enable the matching voyager-cli Cargo feature)",
            parsed.protocol
        ),
    )
    .with_command("doctor")
}

#[cfg(feature = "bolt")]
async fn probe_bolt(parsed: &ParsedUri) -> Result<ProbeReport, Failure> {
    use voyager_drivers::{BoltConnection, ConnectionConfig};

    let mut config = ConnectionConfig::from_uri(parsed.raw.clone());
    config.auth = parsed.auth.clone();
    config.database = parsed.database.clone();
    config.tls = parsed.tls;

    let mut connection = BoltConnection::connect(&config)
        .await
        .map_err(|error| Failure::new(error.code(), error.to_string()).with_command("doctor"))?;
    build_generic_probe_report(parsed, &mut connection, None, Vec::new()).await
}

#[cfg(feature = "postgres")]
async fn probe_postgres(parsed: &ParsedUri) -> Result<ProbeReport, Failure> {
    use voyager_drivers::PostgresConnection;

    let mut connection = PostgresConnection::connect(parsed)
        .await
        .map_err(|error| Failure::new(error.code(), error.to_string()).with_command("doctor"))?;

    let uses_age = parsed.uses_age();

    // The connection is healthy either way: a server without SQL/PGQ is reported
    // as a coded warning, since a plain postgresql:// URI does not say SQL/PGQ is wanted.
    let mut warnings = Vec::new();
    let mut pgq_supported = None;
    let mut detected_server_version = None;
    if !uses_age {
        match probe_pgq_support(&mut connection).await {
            Ok(PgqSupport::Supported) => {
                pgq_supported = Some(true);
            }
            Ok(PgqSupport::Unsupported { server_version, .. }) => {
                pgq_supported = Some(false);
                detected_server_version = server_version.clone();
                warnings.push(CodedWarning::coded(
                    PGQ_UNSUPPORTED_WARNING_CODE,
                    pgq_unavailable_guidance(server_version.as_deref()),
                ));
            }
            Err(error) => {
                warnings.push(CodedWarning::plain(format!(
                    "could not check SQL/PGQ support: {error}"
                )));
            }
        }
    }
    let mut report =
        build_generic_probe_report(parsed, &mut connection, pgq_supported, warnings).await?;
    if report.server_version.is_none() {
        report.server_version = detected_server_version;
    }
    Ok(report)
}

#[cfg(feature = "redis")]
async fn probe_redis(parsed: &ParsedUri) -> Result<ProbeReport, Failure> {
    use voyager_drivers::RedisConnection;

    let mut connection = RedisConnection::connect(parsed)
        .await
        .map_err(|error| Failure::new(error.code(), error.to_string()).with_command("doctor"))?;
    build_generic_probe_report(parsed, &mut connection, None, Vec::new()).await
}

#[cfg(any(feature = "bolt", feature = "postgres", feature = "redis"))]
async fn build_generic_probe_report(
    parsed: &ParsedUri,
    connection: &mut impl voyager_drivers::AsyncConnection,
    pgq_supported: Option<bool>,
    warnings: Vec<CodedWarning>,
) -> Result<ProbeReport, Failure> {
    let info = connection.server_info();
    let engine = exec_cmd::engine_product(parsed.protocol, parsed.uses_age(), Some(&info));
    let tls = tls_label(connection.is_tls());
    let protocol_detail = match parsed.protocol {
        DatabaseProtocol::Bolt => format!(
            "Bolt v{}{tls}",
            info.protocol_version.as_deref().unwrap_or("?")
        ),
        DatabaseProtocol::Postgres => format!("PostgreSQL wire{tls}"),
        DatabaseProtocol::Redis => format!(
            "Redis/{}{tls}",
            info.protocol_version.as_deref().unwrap_or("RESP2")
        ),
        DatabaseProtocol::DuckDb => "DuckDB".to_string(),
    };
    let server_version = info.agent.or(info.version);
    let module_version = info.module_version;
    let latency = measure_ping(connection).await?;
    let _ = connection.close().await;

    Ok(ProbeReport {
        engine: engine.to_string(),
        protocol: exec_cmd::protocol_label(parsed.protocol),
        protocol_detail,
        server_version,
        module_version,
        latency: Some(latency),
        pgq_supported,
        warnings,
    })
}

#[cfg(any(feature = "bolt", feature = "postgres", feature = "redis"))]
fn tls_label(is_tls: bool) -> &'static str {
    if is_tls { " over TLS" } else { "" }
}

#[cfg(any(feature = "bolt", feature = "postgres", feature = "redis"))]
async fn measure_ping(
    connection: &mut impl voyager_drivers::AsyncConnection,
) -> Result<Duration, Failure> {
    let started = std::time::Instant::now();
    connection.ping().await.map_err(|error| {
        Failure::new(error.code(), format!("ping failed: {error}")).with_command("doctor")
    })?;
    Ok(started.elapsed())
}

fn print_connection_report(
    target: &connection::ConnectionTarget,
    report: &ProbeReport,
    format: OutputFormat,
    out: &OutputWriter,
) {
    let parsed = &target.parsed;
    let graph_name = target
        .cfg
        .effective
        .graph_name
        .clone()
        .or_else(|| parsed.params.get("graph").cloned());
    for warning in &report.warnings {
        out.emit_warning(warning);
    }
    if format == OutputFormat::Json {
        let latency_ms = report
            .latency
            .map(|latency| (latency.as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0);
        let endpoint = match parsed.protocol {
            DatabaseProtocol::DuckDb => parsed
                .database
                .clone()
                .unwrap_or_else(|| ":memory:".to_string()),
            _ => parsed.socket_addr(),
        };
        let mut payload = json!({
            "checked": true,
            "profile": target.cfg.active_profile,
            "uri_source": target.uri_source.as_str(),
            "endpoint": endpoint,
            "database": parsed.database,
            "graph_name": graph_name,
            "engine": report.engine,
            "protocol": report.protocol,
            "protocol_detail": report.protocol_detail,
            "server_version": report.server_version,
            "dialect": target.effective_dialect,
            "latency_ms": latency_ms,
            "status": "ok",
        });
        if let Some(pgq) = report.pgq_supported {
            payload["pgq_supported"] = Value::Bool(pgq);
        }
        if let Some(module_version) = &report.module_version {
            payload["module_version"] = Value::String(module_version.clone());
        }
        out.json(&payload);
        return;
    }

    let mut rows = Vec::new();
    if let Some(profile) = &target.cfg.active_profile {
        rows.push(("profile", profile.clone()));
    }
    let endpoint = match parsed.protocol {
        DatabaseProtocol::DuckDb => parsed
            .database
            .clone()
            .unwrap_or_else(|| ":memory:".to_string()),
        _ => parsed.socket_addr(),
    };
    rows.push(("endpoint", endpoint));
    if let Some(database) = &parsed.database {
        rows.push(("database", database.clone()));
    }
    if let Some(graph) = &graph_name {
        rows.push(("graph", graph.clone()));
    }
    rows.push(("engine", report.engine.clone()));
    rows.push((
        "protocol",
        format!("{} ({})", report.protocol, report.protocol_detail),
    ));
    rows.push((
        "server version",
        report
            .server_version
            .clone()
            .unwrap_or_else(|| "unavailable".to_string()),
    ));
    if let Some(module_version) = &report.module_version {
        rows.push(("module version", module_version.clone()));
    }
    rows.push(("dialect", target.effective_dialect.clone()));
    if let Some(pgq) = report.pgq_supported {
        rows.push((
            "sql/pgq",
            if pgq { "supported" } else { "unsupported" }.to_string(),
        ));
    }
    if let Some(latency) = report.latency {
        rows.push((
            "latency",
            format!("{} (ping round trip)", format_latency(latency)),
        ));
    } else {
        rows.push(("latency", "not measured (embedded DuckDB)".to_string()));
    }
    rows.push(("status", "ok".to_string()));
    out.kv_block(&rows);
}

fn format_latency(latency: Duration) -> String {
    format!("{:.3} ms", latency.as_secs_f64() * 1000.0)
}

fn read_stdin_string() -> Result<String, Failure> {
    let mut text = String::new();
    io::stdin().read_to_string(&mut text).map_err(|error| {
        Failure::new(
            voyager_ogm::ErrorCode::IoError,
            format!("cannot read stdin: {error}"),
        )
    })?;
    Ok(text)
}

pub(crate) fn read_input(input: &str) -> Result<String, Failure> {
    if input == "-" {
        read_stdin_string()
    } else {
        fs::read_to_string(input).map_err(|error| {
            Failure::new(
                voyager_ogm::ErrorCode::InvalidPath,
                format!("cannot read '{input}': {error}"),
            )
        })
    }
}

pub(crate) fn read_optional_input(
    input: Option<&str>,
    stdin_tty: bool,
) -> Result<(String, Option<PathBuf>), Failure> {
    match input {
        Some("-") => {
            let text = read_stdin_string()?;
            ensure_non_empty_input(text, "<stdin>")
        }
        Some(path) => Ok((read_input(path)?, Some(PathBuf::from(path)))),
        None => {
            if stdin_tty {
                let msg = "no input file provided and stdin is a terminal; pass <INPUT> or pipe JSON on stdin";
                return Err(Failure::new(voyager_ogm::ErrorCode::InvalidInput, msg));
            }
            let text = read_stdin_string()?;
            ensure_non_empty_input(text, "<stdin>")
        }
    }
}

fn ensure_non_empty_input(text: String, label: &str) -> Result<(String, Option<PathBuf>), Failure> {
    if text.trim().is_empty() {
        let msg = format!("{label} is empty; pass a Query Spec JSON document or a file path");
        return Err(Failure::new(voyager_ogm::ErrorCode::InvalidInput, msg));
    }
    Ok((text, None))
}

struct ParsedSpecInput {
    spec: Value,
    envelope: Option<Value>,
    unwrapped: bool,
    missing_version_and_envelope: bool,
}

fn parse_spec_input(text: &str) -> Result<ParsedSpecInput, Failure> {
    let value: Value = serde_json::from_str(text)
        .map_err(|error| Failure::invalid_spec(format!("<root>: invalid JSON: {error}")))?;
    if let Value::Object(map) = &value {
        if map.contains_key("spec_version") {
            return Ok(ParsedSpecInput {
                spec: value,
                envelope: None,
                unwrapped: false,
                missing_version_and_envelope: false,
            });
        }
        if let Some(spec_obj @ Value::Object(_)) = map.get("spec") {
            let spec = spec_obj.clone();
            return Ok(ParsedSpecInput {
                spec,
                envelope: Some(value),
                unwrapped: true,
                missing_version_and_envelope: false,
            });
        }
        return Ok(ParsedSpecInput {
            spec: value,
            envelope: None,
            unwrapped: false,
            missing_version_and_envelope: true,
        });
    }
    Ok(ParsedSpecInput {
        spec: value,
        envelope: None,
        unwrapped: false,
        missing_version_and_envelope: false,
    })
}

fn print_warnings(warnings: &[String], out: &OutputWriter) {
    for warning in warnings {
        out.warn(warning);
    }
}

fn parameters_to_json(parameters: &HashMap<String, LiteralValue>) -> Result<Value, Failure> {
    let driver_params = literal_map_to_driver_params(parameters)
        .map_err(|error| Failure::new(error.code(), error.to_string()))?;
    let sorted: std::collections::BTreeMap<String, ParamValue> =
        driver_params.into_iter().collect();
    let mut object = Map::new();
    for (name, value) in sorted {
        object.insert(name, parameter_to_output_json(&value));
    }
    Ok(Value::Object(object))
}

/// Encodes a parameter for `compile -f json` using the Query Spec non-finite float
/// sentinel (`{"$voyager_float": "NaN"}`) at every nesting depth. Emitters inline
/// non-finite literals into the statement text, so compiled parameters are
/// normally finite; the sentinel keeps any non-finite parameter encodable.
fn parameter_to_output_json(value: &ParamValue) -> Value {
    match value {
        ParamValue::Float(number) if !number.is_finite() => {
            json!({"$voyager_float": float_token(*number)})
        }
        ParamValue::List(items) => {
            Value::Array(items.iter().map(parameter_to_output_json).collect())
        }
        ParamValue::Map(map) => {
            let sorted: std::collections::BTreeMap<&str, &ParamValue> = map
                .iter()
                .map(|(name, item)| (name.as_str(), item))
                .collect();
            let mut object = Map::with_capacity(sorted.len());
            for (name, item) in sorted {
                object.insert(name.to_string(), parameter_to_output_json(item));
            }
            Value::Object(object)
        }
        ParamValue::Jsonb(inner) => parameter_to_output_json(inner),
        other => other.to_json_value(),
    }
}

fn float_token(number: f64) -> &'static str {
    if number.is_nan() {
        "NaN"
    } else if number.is_sign_positive() {
        "Infinity"
    } else {
        "-Infinity"
    }
}

fn json_optional(value: &Option<String>) -> Value {
    value
        .as_ref()
        .map(|value| Value::String(value.clone()))
        .unwrap_or(Value::Null)
}

fn render_json(value: &Value) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "{}".to_string())
}

#[cfg(test)]
mod tests {
    use super::connection::apply_credentials;
    use super::*;
    #[cfg(any(feature = "bolt", feature = "postgres", feature = "redis"))]
    use crate::error::EXIT_RUNTIME;
    use crate::error::{EXIT_DATA_OR_CHECK, EXIT_USAGE};
    use serde_json::json;
    use voyager_drivers::Auth;

    #[test]
    fn compiled_parameters_tag_non_finite_floats_at_every_depth() {
        let value = ParamValue::List(vec![
            ParamValue::Float(f64::NAN),
            ParamValue::Map(HashMap::from([
                ("inf".to_string(), ParamValue::Float(f64::INFINITY)),
                ("ninf".to_string(), ParamValue::Float(f64::NEG_INFINITY)),
            ])),
        ]);
        assert_eq!(
            parameter_to_output_json(&value),
            json!([
                {"$voyager_float": "NaN"},
                {
                    "inf": {"$voyager_float": "Infinity"},
                    "ninf": {"$voyager_float": "-Infinity"}
                }
            ])
        );
        assert_eq!(
            parameter_to_output_json(&ParamValue::Float(1.5)),
            json!(1.5)
        );
    }

    fn assert_subcommands_document_exit_codes(command: &clap::Command, path: &str) {
        for subcommand in command.get_subcommands() {
            let sub_path = format!("{path} {}", subcommand.get_name());
            let after_help = subcommand
                .get_after_help()
                .map(ToString::to_string)
                .unwrap_or_default();
            assert!(
                after_help.contains("Exit codes:"),
                "{sub_path} --help must document the shared exit codes"
            );
            assert_subcommands_document_exit_codes(subcommand, &sub_path);
        }
    }

    #[test]
    fn every_subcommand_documents_exit_codes() {
        assert_subcommands_document_exit_codes(&Cli::command(), "voyager");
    }

    fn assert_help_renders(command: &mut clap::Command, path: &str) {
        let help = command.render_long_help().to_string();
        assert!(!help.trim().is_empty(), "{path} --help rendered nothing");
        for removed in [
            "minimal",
            "voyager-app",
            "--output-format",
            "--pretty",
            "--no-color",
        ] {
            assert!(
                !help.contains(removed),
                "{path} --help still mentions removed item '{removed}'"
            );
        }
        let names: Vec<String> = command
            .get_subcommands()
            .map(|subcommand| subcommand.get_name().to_string())
            .collect();
        for name in names {
            let subcommand = command
                .find_subcommand_mut(&name)
                .expect("subcommand present");
            assert_help_renders(subcommand, &format!("{path} {name}"));
        }
    }

    #[test]
    fn every_subcommand_help_renders_without_removed_flags() {
        assert_help_renders(&mut Cli::command(), "voyager");
    }

    #[test]
    fn literal_values_map_to_plain_json() {
        let literal = LiteralValue::Map(vec![
            (
                "name".to_string(),
                LiteralValue::String("Alice".to_string()),
            ),
            ("age".to_string(), LiteralValue::Int64(30)),
            (
                "tags".to_string(),
                LiteralValue::List(vec![
                    LiteralValue::String("a".to_string()),
                    LiteralValue::Bool(true),
                ]),
            ),
        ]);

        let converted = ParamValue::try_from(&literal)
            .expect("convert literal map to ParamValue")
            .to_json_value();
        assert_eq!(
            converted,
            json!({"name": "Alice", "age": 30, "tags": ["a", true]})
        );
    }

    #[test]
    fn render_schema_text_bytes_are_stable() {
        use voyager_drivers::introspect::{
            ConstraintEntry, ConstraintKind, EntityKind, IndexEntry, SchemaBuilder, SourceInfo,
        };
        let mut builder = SchemaBuilder::new();
        builder.add_property_type(EntityKind::Node, "Person", "email", Some("STRING"));
        builder.add_property_type(EntityKind::Node, "Person", "name", Some("STRING"));
        builder.add_property_type(EntityKind::Node, "Person", "age", Some("INTEGER"));
        builder.add_property_type(EntityKind::Node, "Person", "note", None);
        builder.add_property_type(EntityKind::Relationship, "KNOWS", "since", Some("INTEGER"));
        builder.add_property_type(EntityKind::Relationship, "KNOWS", "weight", None);
        builder.add_endpoint("KNOWS", Some("Person"), Some("Person"));
        builder.add_endpoint("WORKS_AT", None, Some("Company"));
        builder.add_constraint(ConstraintEntry {
            entity: EntityKind::Node,
            label_or_type: "Person".to_string(),
            properties: vec!["email".to_string()],
            kind: ConstraintKind::Unique,
            property_type: None,
            name: Some("person_email".to_string()),
            engine_type: "UNIQUENESS".to_string(),
            confidence: None,
        });
        builder.add_constraint(ConstraintEntry {
            entity: EntityKind::Node,
            label_or_type: "Person".to_string(),
            properties: vec!["age".to_string()],
            kind: ConstraintKind::Exists,
            property_type: None,
            name: Some("person_age_exists".to_string()),
            engine_type: "EXISTENCE".to_string(),
            confidence: None,
        });
        builder.add_constraint(ConstraintEntry {
            entity: EntityKind::Node,
            label_or_type: "Person".to_string(),
            properties: vec!["name".to_string()],
            kind: ConstraintKind::Key,
            property_type: None,
            name: Some("person_name_key".to_string()),
            engine_type: "KEY".to_string(),
            confidence: None,
        });
        builder.add_constraint(ConstraintEntry {
            entity: EntityKind::Relationship,
            label_or_type: "KNOWS".to_string(),
            properties: vec!["since".to_string()],
            kind: ConstraintKind::Type,
            property_type: Some("INTEGER".to_string()),
            name: None,
            engine_type: "TYPE".to_string(),
            confidence: None,
        });
        builder.add_index(IndexEntry {
            entity: EntityKind::Node,
            labels_or_types: vec!["Person".to_string()],
            properties: vec!["name".to_string()],
            index_type: "BTREE".to_string(),
            name: Some("person_name".to_string()),
            owning_constraint: None,
            engine_type: "BTREE".to_string(),
            options: None,
            confidence: None,
        });
        builder.add_index(IndexEntry {
            entity: EntityKind::Node,
            labels_or_types: vec!["Person".to_string()],
            properties: vec!["email".to_string()],
            index_type: "BTREE".to_string(),
            name: Some("person_email_idx".to_string()),
            owning_constraint: Some("person_email".to_string()),
            engine_type: "BTREE".to_string(),
            options: None,
            confidence: None,
        });
        builder.add_index(IndexEntry {
            entity: EntityKind::Relationship,
            labels_or_types: vec!["KNOWS".to_string()],
            properties: vec!["since".to_string()],
            index_type: "BTREE".to_string(),
            name: Some("knows_since".to_string()),
            owning_constraint: None,
            engine_type: "BTREE".to_string(),
            options: None,
            confidence: None,
        });
        builder.add_index(IndexEntry {
            entity: EntityKind::Node,
            labels_or_types: Vec::new(),
            properties: vec!["any".to_string()],
            index_type: "FULLTEXT".to_string(),
            name: None,
            owning_constraint: None,
            engine_type: "FULLTEXT".to_string(),
            options: None,
            confidence: None,
        });
        let schema = builder.finish(SourceInfo {
            engine: "neo4j".to_string(),
            server_version: Some("5.26.0".to_string()),
            edition: Some("community".to_string()),
            database: Some("neo4j".to_string()),
            sample_size: 1000,
        });
        let expected = "engine: neo4j 5.26.0 (community)\ndatabase: neo4j\nsample size: 1000\nconfidence: sampled\n\nnodes (1):\n  Person\n    age: INTEGER, not null\n    email: STRING, unique\n    name: STRING, primary key, unique, not null, indexed BTREE\n    note: ?\n\nrelationships (2):\n  KNOWS  (:Person)-[:KNOWS]->(:Person)\n    since: INTEGER, indexed BTREE\n    weight: ?\n  WORKS_AT  ()-[:WORKS_AT]->(:Company)\n\nconstraints (4):\n  exists node Person(age) [person_age_exists]\n  unique node Person(email) [person_email]\n  key node Person(name) [person_name_key]\n  type relationship KNOWS(since) :: INTEGER\n\nindexes (4):\n  FULLTEXT node *(any)\n  BTREE node Person(email) [person_email_idx] backs person_email\n  BTREE node Person(name) [person_name]\n  BTREE relationship KNOWS(since) [knows_since]\n";
        assert_eq!(render_schema_text(&schema), expected);
    }

    #[test]
    fn schema_text_lists_properties_constraints_and_indexes() {
        use voyager_drivers::introspect::{
            ConstraintEntry, ConstraintKind, EntityKind, SchemaBuilder, SourceInfo,
        };
        let mut builder = SchemaBuilder::new();
        builder.add_property_type(EntityKind::Node, "Person", "email", Some("STRING NOT NULL"));
        builder.add_endpoint("KNOWS", Some("Person"), Some("Person"));
        builder.add_constraint(ConstraintEntry {
            entity: EntityKind::Node,
            label_or_type: "Person".to_string(),
            properties: vec!["email".to_string()],
            kind: ConstraintKind::Unique,
            property_type: None,
            name: Some("person_email".to_string()),
            engine_type: "UNIQUENESS".to_string(),
            confidence: None,
        });
        let schema = builder.finish(SourceInfo {
            engine: "neo4j".to_string(),
            server_version: Some("5.26.0".to_string()),
            edition: Some("community".to_string()),
            database: None,
            sample_size: 1000,
        });
        let text = render_schema_text(&schema);
        assert!(
            text.starts_with("engine: neo4j 5.26.0 (community)\n"),
            "{text}"
        );
        assert!(
            text.contains("  Person\n    email: STRING, unique\n"),
            "{text}"
        );
        assert!(
            text.contains("  KNOWS  (:Person)-[:KNOWS]->(:Person)"),
            "{text}"
        );
        assert!(
            text.contains("  unique node Person(email) [person_email]"),
            "{text}"
        );
    }

    #[test]
    fn doctor_lists_only_compiled_protocol_features() {
        let features = enabled_driver_features();
        assert_eq!(features.contains("bolt"), cfg!(feature = "bolt"));
        assert_eq!(features.contains("postgres"), cfg!(feature = "postgres"));
        assert_eq!(features.contains("redis"), cfg!(feature = "redis"));
    }

    #[test]
    fn username_is_optional_for_bolt_and_redis() {
        for uri in ["bolt://localhost:7687", "redis://localhost:6379"] {
            let mut parsed = ParsedUri::parse(uri).expect("parse URI");
            apply_credentials("doctor", &mut parsed, None, None).expect("no credentials needed");
            assert_eq!(parsed.auth, Auth::None, "{uri}");
        }
    }

    #[test]
    fn postgres_without_a_username_is_rejected() {
        let mut parsed = ParsedUri::parse("postgresql://localhost:5432/graph").expect("parse URI");
        let failure =
            apply_credentials("doctor", &mut parsed, None, None).expect_err("username required");
        assert_eq!(failure.exit_code(), EXIT_USAGE);
        assert!(
            failure.message.contains("requires a username"),
            "{}",
            failure.message
        );
        assert!(
            failure.message.contains("--username"),
            "{}",
            failure.message
        );
    }

    #[test]
    fn password_without_a_username_is_rejected() {
        let mut parsed = ParsedUri::parse("bolt://localhost:7687").expect("parse URI");
        let failure = apply_credentials("doctor", &mut parsed, None, Some("secret"))
            .expect_err("username required");
        assert_eq!(failure.exit_code(), EXIT_USAGE);
        assert!(
            failure.message.contains("needs a username"),
            "{}",
            failure.message
        );
    }

    #[test]
    fn username_without_a_password_is_kept() {
        let mut parsed = ParsedUri::parse("bolt://localhost:7687").expect("parse URI");
        apply_credentials("doctor", &mut parsed, Some("memgraph"), None)
            .expect("username is enough");
        assert_eq!(
            parsed.auth,
            Auth::Basic {
                username: "memgraph".to_string(),
                password: String::new(),
                realm: None,
            }
        );
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn doctor_treats_graph_param_uri_as_sql_pgq() {
        for (uri, expected_dialect) in [
            (
                "postgresql://postgres@192.0.2.1:5456/voyager_graph?graph=demo_streaming.demo_streaming",
                "sql_pgq",
            ),
            (
                "postgresql://postgres@192.0.2.1:5456/voyager_graph?graph_name=demo",
                "sql_pgq",
            ),
            (
                "postgresql://postgres@192.0.2.1:5456/voyager_graph",
                "sql_pgq",
            ),
            ("age://postgres@192.0.2.1:5455/voyager_graph?graph=g", "age"),
            (
                "age+s://postgres@192.0.2.1:5455/voyager_graph?graph=g",
                "age",
            ),
            ("age+ssc://postgres@192.0.2.1:5455/voyager_graph", "age"),
            ("voyager:age://postgres@192.0.2.1:5455/voyager_graph", "age"),
            (
                "postgresql://postgres@192.0.2.1:5455/voyager_graph?age",
                "age",
            ),
            (
                "postgresql://postgres@192.0.2.1:5455/voyager_graph?age=1",
                "age",
            ),
            (
                "postgresql://postgres@192.0.2.1:5455/voyager_graph?dialect=age",
                "age",
            ),
        ] {
            let parsed = ParsedUri::parse(uri).expect("parse URI");
            let dialect = if parsed.uses_age() { "age" } else { "sql_pgq" };
            assert_eq!(dialect, expected_dialect, "{uri}");
        }
    }

    #[test]
    fn validate_spec_value_preserves_error_code_on_try_build_and_import_errors() {
        let invalid_import = json!({
            "spec_version": 1,
            "bogus": true,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "projections": [["field", "p", "name", null]]
        });
        let failure = validate_spec_value(&invalid_import, false).expect_err("invalid spec");
        assert_eq!(failure.exit_code(), EXIT_DATA_OR_CHECK);
        assert_eq!(failure.error_code, voyager_ogm::ErrorCode::InvalidSpec);

        // try_build() failure (InvalidClause) preserves error.code() instead of defaulting to InvalidSpec.
        let mut builder = voyager_ogm::builder::QueryBuilder::new();
        builder.match_node(Some("p"), vec!["Person".to_string()]);
        let name_prop = builder.prop("p", "name");
        builder.with_clause(
            false,
            vec![voyager_ogm::ast::ProjectionItem {
                expression: name_prop,
                alias: None,
                aggregation: None,
                is_wildcard: false,
            }],
            vec![],
            None,
            None,
            None,
        );
        let p_ident = builder.ident("p");
        builder.select_expr(p_ident, None::<String>);
        let clause_failure = validate_builder(builder).expect_err("try_build failure");
        assert_eq!(clause_failure.exit_code(), EXIT_DATA_OR_CHECK);
        assert_eq!(
            clause_failure.error_code,
            voyager_ogm::ErrorCode::InvalidClause
        );
    }

    #[cfg(any(feature = "bolt", feature = "postgres", feature = "redis"))]
    #[tokio::test]
    async fn doctor_measure_ping_preserves_driver_error_code() {
        use voyager_drivers::{AsyncConnection, NetError, QueryResult};

        struct FailingPingConn;

        impl AsyncConnection for FailingPingConn {
            fn execute<'life0, 'life1, 'life2, 'async_trait>(
                &'life0 mut self,
                _query: &'life1 str,
                _params: &'life2 HashMap<String, voyager_drivers::ParamValue>,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = voyager_drivers::Result<QueryResult>>
                        + Send
                        + 'async_trait,
                >,
            >
            where
                'life0: 'async_trait,
                'life1: 'async_trait,
                'life2: 'async_trait,
                Self: 'async_trait,
            {
                Box::pin(async { unreachable!("not called by measure_ping") })
            }

            fn ping<'life0, 'async_trait>(
                &'life0 mut self,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = voyager_drivers::Result<()>>
                        + Send
                        + 'async_trait,
                >,
            >
            where
                'life0: 'async_trait,
                Self: 'async_trait,
            {
                Box::pin(async { Err(NetError::Timeout("simulated ping timeout".to_string())) })
            }

            fn reset<'life0, 'async_trait>(
                &'life0 mut self,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = voyager_drivers::Result<()>>
                        + Send
                        + 'async_trait,
                >,
            >
            where
                'life0: 'async_trait,
                Self: 'async_trait,
            {
                Box::pin(async { Ok(()) })
            }

            fn is_valid(&self) -> bool {
                true
            }

            fn is_in_transaction(&self) -> bool {
                false
            }

            fn close<'life0, 'async_trait>(
                &'life0 mut self,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = voyager_drivers::Result<()>>
                        + Send
                        + 'async_trait,
                >,
            >
            where
                'life0: 'async_trait,
                Self: 'async_trait,
            {
                Box::pin(async { Ok(()) })
            }
        }

        let mut conn = FailingPingConn;
        let failure = measure_ping(&mut conn)
            .await
            .expect_err("measure_ping should propagate timeout code");
        assert_eq!(failure.exit_code(), EXIT_RUNTIME);
        assert_eq!(failure.error_code, voyager_ogm::ErrorCode::Timeout);
        assert!(
            failure.message.contains("ping failed:"),
            "{}",
            failure.message
        );
    }

    fn normalized_help(help: &str) -> String {
        help.split_whitespace().collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn exec_and_explain_help_document_unrecognised_bolt_products() {
        let mut command = Cli::command();
        let exec = command
            .find_subcommand_mut("exec")
            .expect("exec subcommand");
        let exec_help = normalized_help(&exec.render_long_help().to_string());
        assert!(
            exec_help.contains("positively recognised as Neo4j or Memgraph"),
            "exec --help must document the product recognition rule:\n{exec_help}"
        );
        assert!(
            exec_help.contains("unrecognised or missing products"),
            "exec --help must mention unrecognised or missing products:\n{exec_help}"
        );
        assert!(
            exec_help.contains(
                "client-side mutation rejection on FalkorDB over Bolt and on any Bolt server whose product is not positively recognised as Neo4j or Memgraph"
            ),
            "--read-only help must mention the product recognition rule:\n{exec_help}"
        );

        let mut command = Cli::command();
        let explain = command
            .find_subcommand_mut("explain")
            .expect("explain subcommand");
        let explain_help = normalized_help(&explain.render_long_help().to_string());
        assert!(
            explain_help.contains("positively recognised as Neo4j or Memgraph"),
            "explain --help must document the product recognition rule:\n{explain_help}"
        );
        assert!(
            explain_help.contains("unrecognised or missing products"),
            "explain --help must mention unrecognised or missing products:\n{explain_help}"
        );
    }

    #[cfg(feature = "bolt")]
    #[tokio::test]
    async fn doctor_probe_bolt_preserves_protocol_error_code_offline() {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        // Must stay well above the client's connect budget so the client's own
        // timeout always fires first; otherwise a slow CI runner could see the
        // fake server time out and report ConnectionFailed instead.
        let server_timeout =
            voyager_drivers::ConnectionConfig::default().connect_timeout + Duration::from_secs(20);

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral port");
        let addr = listener.local_addr().expect("local addr");
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(async move {
            let (mut socket, _) = tokio::time::timeout(server_timeout, listener.accept())
                .await
                .expect("fake bolt server timed out waiting for client connection")
                .expect("accept client connection");
            // Drain the 20-byte Bolt handshake before responding so Windows
            // does not tear down the connection with a TCP RST.
            let mut handshake = [0u8; 20];
            tokio::time::timeout(server_timeout, socket.read_exact(&mut handshake))
                .await
                .expect("fake bolt server timed out reading 20-byte Bolt preamble")
                .expect("read 20-byte Bolt preamble");
            socket
                .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
                .await
                .expect("write HTTP 400 response");
            socket.flush().await.expect("flush HTTP 400 response");
            let _ = tokio::time::timeout(server_timeout, done_rx)
                .await
                .expect("fake bolt server timed out waiting for client completion");
        });

        let parsed = ParsedUri::parse(&format!("bolt://127.0.0.1:{}", addr.port())).expect("uri");
        let Err(failure) = probe_bolt(&parsed).await else {
            let _ = done_tx.send(());
            let _ = server.await;
            panic!("bad bolt handshake must fail");
        };
        let _ = done_tx.send(());
        server.await.expect("fake bolt server failed");
        assert_eq!(failure.exit_code(), EXIT_RUNTIME);
        assert_ne!(
            failure.error_code,
            voyager_ogm::ErrorCode::ConnectionFailed,
            "should preserve non-default driver error code, got {:?}",
            failure.error_code
        );
        assert!(
            failure.format_text().starts_with("error: doctor: "),
            "{}",
            failure.format_text()
        );
    }
}

#[cfg(test)]
mod governance_diff_tests;
