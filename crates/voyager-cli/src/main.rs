//! Voyager OGM Command-Line Interface (`voyager`; release installs add the short alias `voy`).
//!
//! The CLI compiles and validates Query Spec v1 JSON documents with the Rust
//! consumer in [`voyager_ogm::spec`], diagnoses database connections through
//! [`voyager_drivers`], and prints a live database schema with
//! [`voyager_drivers::introspect`]. It does not parse query text and does not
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

mod config_cmd;
mod errors_cmd;
mod exec_cmd;
mod logging;
mod migrate;
mod output;

use output::{CodedWarning, ColorChoice, OutputSettings, OutputWriter, StyleRole};
use voyager_drivers::introspect::{DEFAULT_SAMPLE_SIZE, GraphSchema, IntrospectOptions};
#[cfg(feature = "shell")]
mod shell;

#[cfg(feature = "postgres")]
use voyager_drivers::introspect::{
    PGQ_UNSUPPORTED_WARNING_CODE, PgqSupport, pgq_unavailable_guidance, probe_pgq_support,
};
use voyager_drivers::uri::{DatabaseProtocol, ParsedUri};
use voyager_drivers::{Auth, ParamValue, literal_map_to_driver_params};
use voyager_ogm::Dialect;
use voyager_ogm::ast::LiteralValue;
use voyager_ogm::spec::{SpecCompileOptions, build_query, compile, compile_with_report};

/// Exit code for a successful command.
const EXIT_SUCCESS: u8 = 0;
/// Exit code for an invalid Query Spec document or a rejected compilation.
const EXIT_INVALID_SPEC: u8 = 1;
/// Exit code for a CLI argument or usage error (matches clap default).
const EXIT_USAGE: u8 = 2;
/// Exit code for a failed connection, check or catalog query (doctor, introspect).
const EXIT_CHECK: u8 = 3;
/// Exit code for an input/output error.
const EXIT_IO: u8 = 4;
/// Exit code for an engine that `introspect` does not support.
const EXIT_UNSUPPORTED: u8 = 5;
/// Exit code for a query cancelled by Ctrl-C.
const EXIT_CANCELLED: u8 = 130;

const EXIT_HELP: &str = "\
Exit codes:
  0  success
  1  invalid Query Spec document or rejected compilation (compile, validate, fmt, errors)
  2  usage error (bad arguments, missing/empty input, non-interactive confirmation, non-interactive shell)
  3  connection, check or catalog query failure (doctor, introspect) and execution failure (exec, explain, shell)
  4  input/output error (cannot read the spec file, query file, or stdin)
  5  engine not supported by introspect (Apache AGE, DuckDB, PostgreSQL without SQL/PGQ)
  130 cancelled by Ctrl-C (exec, explain)";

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
                  ({\"spec\": ...}) are accepted alongside bare specs. Release archives and the \
                  Python wheel also install the short alias `voy`, which runs this program.",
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
    /// Show build facts, or check a database connection with --uri
    #[command(
        long_about = "Show build facts, or check a database connection with --uri\n\n\
                      Credentials are optional. With no username and no password, doctor connects \
                      without authentication: Bolt uses the `none` authentication scheme and Redis \
                      skips AUTH. PostgreSQL still requires a username. Put the username in the URI \
                      userinfo or pass --username, and read the password from an environment \
                      variable with --password-env. A password without a username is an error.",
        after_help = EXIT_HELP
    )]
    Doctor {
        /// Connection URI to check (bolt://, neo4j://, postgresql://, age://, redis://, falkordb://;
        /// TLS: bolt+s://, bolt+ssc://, rediss://, ?sslmode=..., with ?tls_ca_file=<PEM> for a private CA)
        #[arg(long)]
        uri: Option<String>,

        /// Username for the connection check (overrides the URI userinfo); omit it for servers that do not authenticate
        #[arg(long)]
        username: Option<String>,

        /// Environment variable holding the password (never pass a password on the command line)
        #[arg(long, value_name = "VAR")]
        password_env: Option<String>,

        /// Named configuration profile from voyager.toml / pyproject.toml
        #[arg(long)]
        profile: Option<String>,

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
                      description, has_default, constraints) are null. Property value types and \
                      relationship endpoints come from a sample of at most --sample-size entities \
                      per label or relationship type, unless the engine declares them (PostgreSQL).\n\n\
                      Supported: Neo4j 5.13+ and Memgraph (bolt://), FalkorDB (redis:// or \
                      falkordb://, graph from the URI), PostgreSQL SQL/PGQ (experimental: \
                      PostgreSQL 19 Beta 1-3 and 20 development builds) property graphs \
                      (postgresql://...?graph=<name>). Apache AGE, DuckDB, and PostgreSQL servers \
                      without SQL/PGQ exit with code 5.\n\n\
                      Credentials work as for doctor: URI userinfo or --username, and \
                      --password-env for the password.",
        after_help = EXIT_HELP
    )]
    Introspect {
        /// Connection URI (bolt://, neo4j://, redis://, falkordb://, postgresql://...?graph=<name>)
        #[arg(long)]
        uri: Option<String>,

        /// Named configuration profile from voyager.toml / pyproject.toml
        #[arg(long)]
        profile: Option<String>,

        /// Output format (overrides `[ui] format`)
        #[arg(short, long, value_enum)]
        format: Option<OutputFormat>,

        /// Username (overrides the URI userinfo); omit it for servers that do not authenticate
        #[arg(long)]
        username: Option<String>,

        /// Environment variable holding the password (never pass on the command line)
        #[arg(long, value_name = "VAR")]
        password_env: Option<String>,

        /// Maximum entities sampled per label or relationship type for property types and endpoints (0 disables sampling)
        #[arg(long, value_name = "N", default_value_t = DEFAULT_SAMPLE_SIZE)]
        sample_size: usize,
    },

    /// Run a raw query, Query Spec, or compiled query and stream the rows
    #[command(
        long_about = "Run a raw query, Query Spec, or compiled query and stream the rows\n\n\
                      Choose exactly one input mode: a positional query string (or --file with \
                      --params/--params-file), a Query Spec v1 document with --spec (compiled with \
                      the project dialect), or the JSON emitted by `voyager compile -f json` with \
                      --compiled. Text output defaults to a table; --format json, jsonl, and csv \
                      stream rows as they arrive from Bolt and PostgreSQL, while FalkorDB buffers \
                      the whole RESP reply in the driver. Stdout stops at the project row cap \
                      (default `[defaults] limit`, 100): JSON adds `\"truncated\": true`, while \
                      table, jsonl and csv print one `ROW_LIMIT_REACHED` warning to stderr. \
                      --limit 0 or --all disables the cap, and -o writes a plain ASCII output \
                      to a file atomically without a cap unless --limit is explicit. On error \
                      or Ctrl-C the -o target is not replaced and stdout JSON closes with a \
                      coded error object.\n\n\
                      A profile's read_only guardrail uses wire-level read-only access mode on \
                      Neo4j, Memgraph, PostgreSQL, Apache AGE and FalkorDB; --read-only can only \
                      tighten it. read_only is a guardrail, not a sandbox: use a least-privilege \
                      database role for isolation. protected profiles lex raw statements by the target engine's \
                      rules (SQL vs Cypher), refuse destructive clauses (including DELETE, DETACH \
                      DELETE, REMOVE, DROP, TRUNCATE, property erasure SET x.p = null, and \
                      replace-all SET n = ...) and unknown statement kinds, allow CALL { ... } \
                      subqueries, CYPHER <version> prefixes, PROFILE, LET, FILTER, and FOR when \
                      non-destructive, require every procedure CALL to name a known read-only \
                      procedure, inspect the body of an AGE cypher() call, and block destructive \
                      or metadata-less compiled statements; other function calls inside a read are \
                      not inspected, so protected is a guardrail, not a sandbox.\n\n\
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
                      FalkorDB profile refuses raw --analyze (GRAPH.PROFILE has no read-only mode), and \
                      compiled input uses its mutation flags (unknown means mutating). Bolt mode `r` \
                      and PostgreSQL read-only transactions still reject hidden writes on the other \
                      engines. FalkorDB uses GRAPH.EXPLAIN, and --analyze uses GRAPH.PROFILE.",
        after_help = EXIT_HELP
    )]
    Explain(exec_cmd::ExplainArgs),

    /// Start an interactive multi-engine REPL with history, highlighting and schema autocomplete
    #[command(
        long_about = "Start an interactive multi-engine REPL with history, highlighting and schema autocomplete\n\n\
                      Connects with the same URI, profile and credential flags as exec, then reads \
                      statements until a line ends with `;` outside strings and comments (multiline \
                      editing otherwise). Ctrl-C cancels a running query or clears the prompt, and \
                      Ctrl-D exits. History is stored per profile under the platform data directory \
                      (never in the project), with mode 0600, and lines that look like they contain \
                      credentials are not recorded.\n\n\
                      Meta-commands: :schema :labels :rels :indexes :profile :format :params \
                      :begin :commit :rollback :compile :explain :timing :limit :export :refresh \
                      :help :quit. Run :help inside the shell for usage. Schema autocomplete uses \
                      catalog introspection with sample_size = 0 on connect and on :refresh, so it \
                      never scans graph data.\n\n\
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
                      `envelope_unwrapped` when an envelope was unwrapped.",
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

        /// Graph name used by the SQL/PGQ and Apache AGE emitters
        #[arg(long)]
        graph_name: Option<String>,

        /// Run the AST optimiser before emission (default: enabled at `standard`)
        #[arg(long, overrides_with = "no_optimize")]
        optimize: bool,

        /// Disable AST optimisation before emission (equivalent to `--optimization-level none`)
        #[arg(long, overrides_with = "optimize")]
        no_optimize: bool,

        /// Optimiser level: none, standard or aggressive
        #[arg(long, value_name = "LEVEL")]
        optimization_level: Option<String>,
    },

    /// Validate a Query Spec v1 document without compiling output
    #[command(
        long_about = "Validate a Query Spec v1 document without compiling output\n\n\
                      Accepts a bare Query Spec v1 JSON object or a spec vector envelope \
                      ({\"spec\": ...}) from a file, `-`, or piped stdin. Exits 0 silently when \
                      valid in text mode; in JSON mode prints {\"valid\": true, ...}; on failure \
                      prints `<json-pointer>: <message> (<CODE>)` to stderr (or structured JSON with \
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
    #[command(after_help = EXIT_HELP)]
    Migrate(migrate::MigrateArgs),

    /// Initialize a starter voyager.toml (or [tool.voyager] in pyproject.toml)
    #[command(after_help = EXIT_HELP)]
    Init(config_cmd::InitArgs),

    /// Inspect resolved project configuration with secrets redacted
    #[command(after_help = EXIT_HELP)]
    Config(config_cmd::ConfigArgs),

    /// Manage trust for `[project] schema_command` and committed `password_env` variables
    #[command(after_help = EXIT_HELP)]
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

#[derive(Debug)]
struct FailureInner {
    code: u8,
    error_code: voyager_ogm::ErrorCode,
    message: String,
    text_message: Option<String>,
    context: Map<String, Value>,
    statement: Option<String>,
    hint: Option<String>,
    position: Option<Value>,
}

#[derive(Debug)]
struct Failure(Box<FailureInner>);

impl std::ops::Deref for Failure {
    type Target = FailureInner;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl std::ops::DerefMut for Failure {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

fn strip_spec_error_prefix<'a>(message: &'a str, path: Option<&str>) -> &'a str {
    if let Some(pointer) = path.filter(|pointer| !pointer.is_empty()) {
        let prefix = format!("Invalid query spec at '{pointer}': ");
        if let Some(rest) = message.strip_prefix(&prefix) {
            return rest;
        }
    } else if let Some(rest) = message.strip_prefix("Invalid query spec at the document root: ") {
        return rest;
    }
    message
}

impl Failure {
    fn new(code: u8, error_code: voyager_ogm::ErrorCode, message: impl Into<String>) -> Self {
        Self(Box::new(FailureInner {
            code,
            error_code,
            message: message.into(),
            text_message: None,
            context: Map::new(),
            statement: None,
            hint: None,
            position: None,
        }))
    }

    fn with_text_message(mut self, text_message: impl Into<String>) -> Self {
        self.0.text_message = Some(text_message.into());
        self
    }

    fn with_context(mut self, key: impl Into<String>, value: Value) -> Self {
        self.0.context.insert(key.into(), value);
        self
    }

    fn with_statement(mut self, statement: impl Into<String>) -> Self {
        self.0.statement = Some(statement.into());
        self
    }

    fn with_hint(mut self, hint: impl Into<String>) -> Self {
        self.0.hint = Some(hint.into());
        self
    }

    fn with_position(mut self, position: Value) -> Self {
        self.0.position = Some(position);
        self
    }

    fn text(&self) -> &str {
        self.text_message.as_deref().unwrap_or(&self.message)
    }

    fn to_json_value(&self) -> Value {
        let mut document = Map::new();
        document.insert(
            "code".to_string(),
            Value::String(self.error_code.as_str().to_string()),
        );
        document.insert("severity".to_string(), Value::String("error".to_string()));
        document.insert("message".to_string(), Value::String(self.message.clone()));
        document.insert(
            "cause_kind".to_string(),
            Value::String(self.error_code.cause_kind().to_string()),
        );
        document.insert("context".to_string(), Value::Object(self.context.clone()));
        document.insert("docs_url".to_string(), Value::Null);
        if let Some(statement) = &self.statement {
            document.insert("statement".to_string(), Value::String(statement.clone()));
        }
        if let Some(hint) = &self.hint {
            document.insert("hint".to_string(), Value::String(hint.clone()));
        }
        if let Some(position) = &self.position {
            document.insert("position".to_string(), position.clone());
        }
        Value::Object(document)
    }

    fn invalid(error: &voyager_ogm::spec::SpecError) -> Self {
        let path = error
            .path()
            .filter(|pointer| !pointer.is_empty())
            .unwrap_or("<root>");
        let detail = strip_spec_error_prefix(error.message(), error.path());
        let mut failure = Self::new(EXIT_INVALID_SPEC, error.code(), format!("{path}: {detail}"))
            .with_text_message(format!("{path}: {detail} ({})", error.code()));
        if let Some(pointer) = error.path().filter(|pointer| !pointer.is_empty()) {
            failure = failure.with_context("path", Value::String(pointer.to_string()));
        }
        failure
    }

    fn invalid_with_hint(
        error: &voyager_ogm::spec::SpecError,
        missing_version_and_envelope: bool,
    ) -> Self {
        let mut failure = Self::invalid(error);
        if missing_version_and_envelope {
            let hint = "\nhint: pass a bare Query Spec with \"spec_version\": 1, or a spec vector envelope {\"spec\": {\"spec_version\": 1, ...}}";
            failure.message.push_str(hint);
            if let Some(text) = failure.text_message.as_mut() {
                text.push_str(hint);
            }
        }
        failure
    }

    fn invalid_spec(message: impl Into<String>) -> Self {
        let msg = message.into();
        let suffix = format!("({})", voyager_ogm::ErrorCode::InvalidSpec);
        let text = if msg.ends_with(&suffix) {
            msg.clone()
        } else {
            format!("{msg} {suffix}")
        };
        Self::new(EXIT_INVALID_SPEC, voyager_ogm::ErrorCode::InvalidSpec, msg)
            .with_text_message(text)
    }

    fn io(error_code: voyager_ogm::ErrorCode, message: impl Into<String>) -> Self {
        Self::new(EXIT_IO, error_code, message)
    }

    fn check(error_code: voyager_ogm::ErrorCode, message: impl Into<String>) -> Self {
        let msg = message.into();
        let text = format!("{msg} ({error_code})");
        Self::new(EXIT_CHECK, error_code, msg).with_text_message(text)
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
            Commands::Shell(_) => Some(OutputFormat::Text),
            Commands::Errors(args) => args.format,
            Commands::Migrate(args) => args.output_format(),
            Commands::Init(args) => args.format,
            Commands::Config(args) => args.output_format(),
            Commands::Trust(args) => args.format,
            Commands::Completions { .. } => Some(OutputFormat::Text),
        }
    }
}

fn resolve_ui_settings(env_file: Option<&PathBuf>) -> (OutputFormat, Option<bool>) {
    let cfg = voyager_ogm::config::load_project_config(&voyager_ogm::config::ConfigLoadOptions {
        env_file: env_file.cloned(),
        ..voyager_ogm::config::ConfigLoadOptions::default()
    })
    .ok();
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
            if !err.use_stderr() {
                err.exit();
            }
            let (ui_format, cfg_color) = resolve_ui_settings(None);
            let wants_json = raw_args_request_json() || ui_format == OutputFormat::Json;
            if wants_json {
                let settings = OutputSettings::resolve(
                    OutputFormat::Json,
                    raw_args_color_choice(),
                    true,
                    false,
                    false,
                    cfg_color,
                );
                let out = OutputWriter::new(settings);
                let failure = Failure::new(
                    EXIT_USAGE,
                    voyager_ogm::ErrorCode::InvalidInput,
                    err.to_string().trim().to_string(),
                )
                .with_context("kind", Value::String(format!("{:?}", err.kind())));
                out.emit_failure(&failure);
                return ExitCode::from(EXIT_USAGE);
            }
            err.exit();
        }
    };
    let (ui_format, cfg_color) = resolve_ui_settings(cli.env_file.as_ref());
    let output_format = cli.cli_output_format().unwrap_or(ui_format);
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

    match Box::pin(run(cli, &out)).await {
        Ok(()) => ExitCode::from(EXIT_SUCCESS),
        Err(failure) => {
            out.emit_failure(&failure);
            ExitCode::from(failure.code)
        }
    }
}

async fn run(cli: Cli, out: &OutputWriter) -> Result<(), Failure> {
    let env_file = cli.env_file;
    match cli.command {
        Commands::Doctor {
            uri,
            username,
            password_env,
            profile,
            format,
        } => {
            Box::pin(run_doctor(
                uri,
                username,
                password_env,
                profile,
                env_file,
                format.unwrap_or(out.settings().format),
                out,
            ))
            .await
        }
        Commands::Introspect {
            uri,
            profile,
            format,
            username,
            password_env,
            sample_size,
        } => {
            Box::pin(run_introspect(
                IntrospectRequest {
                    uri,
                    profile,
                    format: format.unwrap_or(out.settings().format),
                    username,
                    password_env,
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
                    EXIT_USAGE,
                    voyager_ogm::ErrorCode::UnsupportedFeature,
                    "shell: this build was compiled without shell support (enable the shell Cargo feature)",
                )
                .with_text_message(
                    "shell: this build was compiled without shell support (enable the shell Cargo feature) (UNSUPPORTED_FEATURE)",
                ))
            }
        }
        Commands::Compile {
            input,
            dialect,
            format,
            show_params,
            explain_optimizations,
            graph_name,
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
                optimize_flag: if optimize {
                    Some(true)
                } else if no_optimize {
                    Some(false)
                } else {
                    None
                },
                optimization_level,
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
    optimize_flag: Option<bool>,
    optimization_level: Option<String>,
    env_file: Option<PathBuf>,
}

fn parse_dialect_list(raw: &str, out: &OutputWriter) -> Result<Vec<Dialect>, Failure> {
    let parts: Vec<&str> = raw.split(',').map(str::trim).collect();
    if parts.is_empty() || parts.iter().any(|p| p.is_empty()) {
        return Err(Failure::new(
            EXIT_USAGE,
            voyager_ogm::ErrorCode::InvalidInput,
            format!("invalid dialect list '{raw}': dialect names cannot be empty"),
        )
        .with_text_message(format!(
            "invalid dialect list '{raw}': dialect names cannot be empty (INVALID_INPUT)"
        ))
        .with_context("dialect", Value::String(raw.to_string())));
    }
    let mut dialects = Vec::with_capacity(parts.len());
    let mut seen: Vec<&'static str> = Vec::new();
    for part in parts {
        let parsed: Dialect = part.parse().map_err(|error: voyager_ogm::Error| {
            Failure::new(EXIT_USAGE, error.code(), error.to_string())
                .with_text_message(format!("{error} ({})", error.code()))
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
    let cli_single_or_multi = req.dialect.clone();
    let cfg = voyager_ogm::config::load_project_config(&voyager_ogm::config::ConfigLoadOptions {
        env_file: req.env_file,
        optimize: req.optimize_flag,
        optimization_level: req.optimization_level.clone(),
        ..voyager_ogm::config::ConfigLoadOptions::default()
    })
    .map_err(|err| config_cmd::map_config_err("compile", err))?;

    let raw_dialect = cli_single_or_multi.unwrap_or_else(|| cfg.effective.dialect.clone());
    let dialects = parse_dialect_list(&raw_dialect, out)?;
    let optimize = cfg.effective.optimize;
    let optimization_level = cfg.effective.optimization_level;
    let format = req.format;
    let show_params = req.show_params;
    let explain_optimizations = req.explain_optimizations;
    let graph_name = req.graph_name.or(cfg.effective.graph_name);

    let (text, _) = read_optional_input(req.input.as_deref(), out.settings().stdin_tty)?;
    let parsed = parse_spec_input(&text)?;
    let options = SpecCompileOptions {
        graph_name,
        optimize,
        optimization_level,
        use_cache: !explain_optimizations,
    };

    if dialects.len() == 1 {
        let parsed_dialect = dialects[0].clone();
        let (result, report) =
            if explain_optimizations {
                compile_with_report(&parsed.spec, parsed_dialect.canonical_name(), &options)
                    .map_err(|error| {
                        print_warnings(error.warnings(), out);
                        Failure::invalid_with_hint(&error, parsed.missing_version_and_envelope)
                            .with_context(
                                "dialect",
                                Value::String(parsed_dialect.canonical_name().to_string()),
                            )
                    })?
            } else {
                let res = compile(&parsed.spec, parsed_dialect.canonical_name(), &options)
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
        let (result, report) = if explain_optimizations {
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

fn validate_builder(builder: voyager_ogm::builder::QueryBuilder) -> Result<(), Failure> {
    builder.try_build().map_err(|error| {
        Failure::new(EXIT_INVALID_SPEC, error.code(), format!("<root>: {error}"))
            .with_text_message(format!("<root>: {error} ({})", error.code()))
    })?;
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
            "<root>: unknown dialect '{key}' in vector 'expected' (INVALID_SPEC)"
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
                "<root>: --check-expected requires a spec vector envelope with an 'expected' object (INVALID_SPEC)",
            )
        })?;

    if let Some(expected_error) = expected.get("error").and_then(Value::as_str) {
        let expected_path = expected.get("path").and_then(Value::as_str).unwrap_or("");
        match build_query(&parsed.spec) {
            Ok(builder) => match builder.try_build() {
                Ok(_) => {
                    return Err(Failure::invalid_spec(format!(
                        "<root>: expected {expected_error} at '{expected_path}', but spec validated successfully (MISMATCH)"
                    )));
                }
                Err(error) => {
                    let actual_code = error.code().to_string();
                    if actual_code != expected_error || !expected_path.is_empty() {
                        return Err(Failure::invalid_spec(format!(
                            "<root>: expected {expected_error} at '{expected_path}', got {actual_code} at '' (MISMATCH)"
                        )));
                    }
                }
            },
            Err(error) => {
                let actual_code = error.code().to_string();
                let actual_path = error.path().unwrap_or("");
                if actual_code != expected_error || actual_path != expected_path {
                    return Err(Failure::invalid_spec(format!(
                        "<root>: expected {expected_error} at '{expected_path}', got {actual_code} at '{actual_path}' (MISMATCH)"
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
                        "<root>: {dialect_key}: expected error {expected_error}, but compilation succeeded (MISMATCH)"
                    )));
                }
                Err(error) => {
                    let actual_code = error.code().to_string();
                    if actual_code != expected_error {
                        return Err(Failure::invalid_spec(format!(
                            "<root>: {dialect_key}: expected error {expected_error}, got {actual_code} (MISMATCH)"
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
                "<root>: {dialect_key}: compiled statement does not match expected (MISMATCH)"
            )));
        }
        let actual_params = parameters_to_json(&result.compiled.parameters)?;
        if actual_params != expected_entry["parameters"] {
            return Err(Failure::invalid_spec(format!(
                "<root>: {dialect_key}: compiled parameters do not match expected (MISMATCH)"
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
    const KEY_ORDER: [&str; 11] = [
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
        Failure::io(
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
            return Err(Failure::new(
                EXIT_INVALID_SPEC,
                voyager_ogm::ErrorCode::FmtCheckFailed,
                msg.clone(),
            )
            .with_text_message(format!("{msg} (FMT_CHECK_FAILED)"))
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
            Failure::io(
                voyager_ogm::ErrorCode::IoError,
                format!("cannot write '{}': {error}", file_path.display()),
            )
            .with_text_message(format!(
                "error: cannot write '{}': {error}",
                file_path.display()
            ))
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

/// Writes `bytes` to a sibling temporary file and renames it over the resolved target,
/// resolving symlinks and preserving the original file's permissions.
fn write_file_atomic(path: &std::path::Path, bytes: &[u8]) -> io::Result<()> {
    let mut writer = output::open_atomic_file(path)?;
    writer.write_all(bytes)?;
    writer.commit()
}

async fn run_doctor(
    uri: Option<String>,
    username: Option<String>,
    password_env: Option<String>,
    profile: Option<String>,
    env_file: Option<PathBuf>,
    format: OutputFormat,
    out: &OutputWriter,
) -> Result<(), Failure> {
    let explicit_target = uri.is_some()
        || profile.is_some()
        || env::var_os("VOYAGER_URI").is_some_and(|v| !v.is_empty())
        || env::var_os("VOYAGER_PROFILE").is_some_and(|v| !v.is_empty());

    if !explicit_target && env_file.is_none() {
        if username.is_some() || password_env.is_some() {
            out.warn("--username and --password-env only apply to doctor --uri; ignoring them");
        }
        print_build_facts(format, out);
        return Ok(());
    }

    let cfg = voyager_ogm::config::load_project_config(&voyager_ogm::config::ConfigLoadOptions {
        env_file,
        profile,
        uri: uri.clone(),
        username: username.clone(),
        password_env: password_env.clone(),
        ..voyager_ogm::config::ConfigLoadOptions::default()
    })
    .map_err(|err| config_cmd::map_config_err("doctor", err))?;

    for warning in &cfg.warnings {
        out.warn(warning);
    }

    let effective_uri = if explicit_target {
        cfg.effective.uri.clone()
    } else {
        uri.or_else(|| {
            cfg.lookup_env("VOYAGER_URI")
                .filter(|v| !v.trim().is_empty())
        })
    };

    match effective_uri {
        None => {
            if username.is_some() || password_env.is_some() {
                out.warn("--username and --password-env only apply to doctor --uri; ignoring them");
            }
            print_build_facts(format, out);
            Ok(())
        }
        Some(target_uri) => {
            let parsed = connection_uri_with_config("doctor", &target_uri, &cfg)?;
            let report = {
                let _spin = out.spinner("Checking database connection...");
                probe_connection(&parsed).await?
            };
            print_connection_report(&parsed, &report, format, out);
            Ok(())
        }
    }
}

/// Parses `uri` and applies credentials resolved from CLI flags, env / `--env-file`, and config.
pub(crate) fn connection_uri_with_config(
    command: &str,
    uri: &str,
    cfg: &voyager_ogm::config::ResolvedVoyagerConfig,
) -> Result<ParsedUri, Failure> {
    let mut parsed = ParsedUri::parse(uri).map_err(|error| {
        Failure::check(error.code(), format!("{command}: {error}"))
            .with_context("command", Value::String(command.to_string()))
    })?;
    let password = match &cfg.effective.password_env {
        Some(variable) => Some(cfg.lookup_env(variable).ok_or_else(|| {
            Failure::check(
                voyager_ogm::ErrorCode::MissingCredentials,
                format!("{command}: environment variable '{variable}' is not set (--password-env)"),
            )
            .with_context("command", Value::String(command.to_string()))
        })?),
        None => cfg.effective.password.clone(),
    };
    apply_credentials(
        command,
        &mut parsed,
        cfg.effective.username.as_deref(),
        password.as_deref(),
    )?;
    Ok(parsed)
}

/// Connection target resolved from CLI flags, environment variables, and project config.
pub(crate) struct ConnectionTarget {
    pub(crate) cfg: voyager_ogm::config::ResolvedVoyagerConfig,
    pub(crate) parsed: ParsedUri,
}

/// Resolves a connection URI with the same precedence for every networked command.
///
/// An explicit `--profile` wins over `VOYAGER_URI`, then project defaults apply;
/// `VOYAGER_PROFILE` and `[project] default_profile` work without `--profile` or
/// `--uri` because clap no longer treats `--uri` as mandatory.
pub(crate) fn resolve_connection_target(
    command: &str,
    uri: Option<String>,
    profile: Option<String>,
    username: Option<String>,
    password_env: Option<String>,
    env_file: Option<PathBuf>,
    out: &OutputWriter,
) -> Result<ConnectionTarget, Failure> {
    let cfg = voyager_ogm::config::load_project_config(&voyager_ogm::config::ConfigLoadOptions {
        env_file,
        profile,
        uri,
        username,
        password_env,
        ..voyager_ogm::config::ConfigLoadOptions::default()
    })
    .map_err(|error| config_cmd::map_config_err(command, error))?;

    for warning in &cfg.warnings {
        out.warn(warning);
    }

    let Some(target_uri) = cfg.effective.uri.as_deref() else {
        let message = format!(
            "{command}: no connection URI provided: pass --uri, set VOYAGER_URI, or configure a profile"
        );
        return Err(Failure::new(
            EXIT_USAGE,
            voyager_ogm::ErrorCode::InvalidInput,
            message.clone(),
        )
        .with_text_message(format!("{message} (INVALID_INPUT)")));
    };
    let mut parsed = connection_uri_with_config(command, target_uri, &cfg)?;
    if let Some(graph) = &cfg.effective.graph_name
        && matches!(
            parsed.protocol,
            DatabaseProtocol::Redis | DatabaseProtocol::Postgres
        )
    {
        parsed.params.insert("graph".to_string(), graph.clone());
        if parsed.protocol == DatabaseProtocol::Redis {
            parsed.database = Some(graph.clone());
        }
    }
    if parsed.protocol == DatabaseProtocol::Postgres
        && cfg.effective.dialect.eq_ignore_ascii_case("age")
    {
        parsed
            .params
            .insert("dialect".to_string(), "age".to_string());
    }
    if let Some(database) = &cfg.effective.database
        && parsed.protocol != DatabaseProtocol::Redis
    {
        parsed.database = Some(database.clone());
    }
    Ok(ConnectionTarget { cfg, parsed })
}

struct IntrospectRequest {
    uri: Option<String>,
    profile: Option<String>,
    format: OutputFormat,
    username: Option<String>,
    password_env: Option<String>,
    sample_size: usize,
    env_file: Option<PathBuf>,
}

async fn run_introspect(req: IntrospectRequest, out: &OutputWriter) -> Result<(), Failure> {
    let IntrospectRequest {
        uri,
        profile,
        format,
        username,
        password_env,
        sample_size,
        env_file,
    } = req;
    let ConnectionTarget { parsed, .. } = resolve_connection_target(
        "introspect",
        uri,
        profile,
        username,
        password_env,
        env_file,
        out,
    )?;
    let options = IntrospectOptions { sample_size };
    let schema = {
        let _spin = out.spinner("Introspecting database schema...");
        voyager_drivers::introspect(&parsed, &options)
            .await
            .map_err(|error| {
                let code = if error.code() == voyager_ogm::ErrorCode::UnsupportedFeature {
                    EXIT_UNSUPPORTED
                } else {
                    EXIT_CHECK
                };
                Failure::new(
                    code,
                    error.code(),
                    format!(
                        "introspect: {}",
                        voyager_drivers::introspect::describe_error(&error)
                    ),
                )
                .with_context("command", Value::String("introspect".to_string()))
            })?
    };
    match format {
        OutputFormat::Json => out.json(&schema.to_json_value()),
        OutputFormat::Text => out.stdout_str(&render_schema_text(&schema)),
    }
    Ok(())
}

/// Renders a schema as an indented text summary.
pub(crate) fn render_schema_text(schema: &GraphSchema) -> String {
    use std::fmt::Write as _;
    use voyager_drivers::introspect::{EntityKind, PropertyEntry};

    fn property_line(out: &mut String, property: &PropertyEntry) {
        let mut facts = vec![
            property
                .type_name
                .clone()
                .unwrap_or_else(|| "?".to_string()),
        ];
        if property.primary_key == Some(true) {
            facts.push("primary key".to_string());
        }
        if property.unique {
            facts.push("unique".to_string());
        }
        if !property.nullable {
            facts.push("not null".to_string());
        }
        if property.indexed {
            facts.push(format!(
                "indexed {}",
                property.index_type.as_deref().unwrap_or("")
            ));
        }
        let _ = writeln!(
            out,
            "    {}: {}",
            property.name,
            facts.join(", ").trim_end()
        );
    }
    fn entity(kind: EntityKind) -> &'static str {
        match kind {
            EntityKind::Node => "node",
            EntityKind::Relationship => "relationship",
        }
    }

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
            property_line(&mut out, property);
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
            property_line(&mut out, property);
        }
    }
    let _ = writeln!(out, "\nconstraints ({}):", schema.constraints.len());
    for constraint in &schema.constraints {
        let kind = match constraint.kind {
            voyager_drivers::introspect::ConstraintKind::Unique => "unique",
            voyager_drivers::introspect::ConstraintKind::Exists => "exists",
            voyager_drivers::introspect::ConstraintKind::Key => "key",
            voyager_drivers::introspect::ConstraintKind::Type => "type",
        };
        let mut line = format!(
            "  {kind} {} {}({})",
            entity(constraint.entity),
            constraint.label_or_type,
            constraint.properties.join(", ")
        );
        if let Some(property_type) = &constraint.property_type {
            let _ = write!(line, " :: {property_type}");
        }
        if let Some(name) = &constraint.name {
            let _ = write!(line, " [{name}]");
        }
        let _ = writeln!(out, "{line}");
    }
    let _ = writeln!(out, "\nindexes ({}):", schema.indexes.len());
    for index in &schema.indexes {
        let mut line = format!(
            "  {} {} {}({})",
            index.index_type,
            entity(index.entity),
            if index.labels_or_types.is_empty() {
                "*".to_string()
            } else {
                index.labels_or_types.join("|")
            },
            index.properties.join(", ")
        );
        if let Some(name) = &index.name {
            let _ = write!(line, " [{name}]");
        }
        if let Some(owner) = &index.owning_constraint {
            let _ = write!(line, " backs {owner}");
        }
        let _ = writeln!(out, "{line}");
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

fn print_build_facts(format: OutputFormat, out: &OutputWriter) {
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
        (
            "connection checks",
            "run `voyager doctor --uri <URI>`".to_string(),
        ),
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

fn apply_credentials(
    command: &str,
    parsed: &mut ParsedUri,
    username: Option<&str>,
    password: Option<&str>,
) -> Result<(), Failure> {
    let (mut current_user, mut current_password) = match &parsed.auth {
        Auth::Basic {
            username, password, ..
        } => (username.clone(), password.clone()),
        _ => (String::new(), String::new()),
    };

    if let Some(username) = username {
        current_user = username.to_string();
    }
    if let Some(password) = password {
        current_password = password.to_string();
    }

    if current_user.is_empty() {
        if !current_password.is_empty() {
            return Err(Failure::check(
                voyager_ogm::ErrorCode::MissingCredentials,
                format!(
                    "{command}: a password needs a username; put the username in the URI or pass --username"
                ),
            )
            .with_context("command", Value::String(command.to_string())));
        }
        return match parsed.protocol {
            // PostgreSQL has no anonymous login: the startup message must name a role.
            DatabaseProtocol::Postgres => Err(Failure::check(
                voyager_ogm::ErrorCode::MissingCredentials,
                format!(
                    "{command}: PostgreSQL requires a username; put it in the URI (for example postgresql://user@host:5432/database) or pass --username"
                ),
            )
            .with_context("command", Value::String(command.to_string()))),
            // Bolt sends the `none` authentication scheme and Redis skips AUTH, which is
            // what servers without authentication expect.
            _ => {
                parsed.auth = Auth::None;
                Ok(())
            }
        };
    }

    parsed.auth = Auth::Basic {
        username: current_user.clone(),
        password: current_password.clone(),
        realm: None,
    };
    let password_opt = if current_password.is_empty() {
        None
    } else {
        Some(current_password.as_str())
    };
    parsed.raw =
        voyager_drivers::inject_uri_credentials(&parsed.raw, Some(&current_user), password_opt)
            .map_err(|error| {
                Failure::check(error.code(), format!("{command}: {error}"))
                    .with_context("command", Value::String(command.to_string()))
            })?;
    Ok(())
}

struct ProbeReport {
    protocol: String,
    server_version: Option<String>,
    latency: Duration,
    dialect: &'static str,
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
        DatabaseProtocol::DuckDb => Err(Failure::check(
            voyager_ogm::ErrorCode::UnsupportedFeature,
            "doctor: DuckDB is embedded and does not use a network connection; doctor --uri cannot check it",
        )),
    }
}

#[cfg(any(
    not(feature = "bolt"),
    not(feature = "postgres"),
    not(feature = "redis")
))]
fn missing_feature(parsed: &ParsedUri) -> Failure {
    Failure::check(
        voyager_ogm::ErrorCode::UnsupportedFeature,
        format!(
            "doctor: this build has no driver support for {} (enable the matching voyager-cli Cargo feature)",
            parsed.protocol
        ),
    )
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
        .map_err(|error| Failure::check(error.code(), format!("doctor: {error}")))?;
    build_generic_probe_report(parsed, &mut connection, "cypher", None, Vec::new()).await
}

#[cfg(feature = "postgres")]
fn postgres_probe_dialect(parsed: &ParsedUri) -> &'static str {
    if parsed.uses_age() { "age" } else { "sql_pgq" }
}

#[cfg(feature = "postgres")]
async fn probe_postgres(parsed: &ParsedUri) -> Result<ProbeReport, Failure> {
    use voyager_drivers::PostgresConnection;

    let mut connection = PostgresConnection::connect(parsed)
        .await
        .map_err(|error| Failure::check(error.code(), format!("doctor: {error}")))?;

    let dialect = postgres_probe_dialect(parsed);
    let uses_age = dialect == "age";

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
        build_generic_probe_report(parsed, &mut connection, dialect, pgq_supported, warnings)
            .await?;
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
        .map_err(|error| Failure::check(error.code(), format!("doctor: {error}")))?;
    build_generic_probe_report(parsed, &mut connection, "cypher", None, Vec::new()).await
}

#[cfg(any(feature = "bolt", feature = "postgres", feature = "redis"))]
async fn build_generic_probe_report(
    parsed: &ParsedUri,
    connection: &mut impl voyager_drivers::AsyncConnection,
    dialect: &'static str,
    pgq_supported: Option<bool>,
    warnings: Vec<CodedWarning>,
) -> Result<ProbeReport, Failure> {
    let info = connection.server_info();
    let tls = tls_label(connection.is_tls());
    let protocol = match parsed.protocol {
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
    let latency = measure_ping(connection).await?;
    let _ = connection.close().await;

    Ok(ProbeReport {
        protocol,
        server_version,
        latency,
        dialect,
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
    connection
        .ping()
        .await
        .map_err(|error| Failure::check(error.code(), format!("doctor: ping failed: {error}")))?;
    Ok(started.elapsed())
}

fn print_connection_report(
    parsed: &ParsedUri,
    report: &ProbeReport,
    format: OutputFormat,
    out: &OutputWriter,
) {
    for warning in &report.warnings {
        out.emit_warning(warning);
    }
    if format == OutputFormat::Json {
        let latency_ms = (report.latency.as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0;
        let mut payload = json!({
            "endpoint": parsed.socket_addr(),
            "database": parsed.database,
            "protocol": report.protocol,
            "server_version": report.server_version,
            "dialect": report.dialect,
            "latency_ms": latency_ms,
            "status": "ok",
        });
        if let Some(pgq) = report.pgq_supported {
            payload["pgq_supported"] = Value::Bool(pgq);
        }
        out.json(&payload);
        return;
    }

    let mut rows = vec![("endpoint", parsed.socket_addr())];
    if let Some(database) = &parsed.database {
        rows.push(("database", database.clone()));
    }
    rows.push(("protocol", report.protocol.clone()));
    rows.push((
        "server version",
        report
            .server_version
            .clone()
            .unwrap_or_else(|| "unavailable".to_string()),
    ));
    rows.push(("dialect", report.dialect.to_string()));
    if let Some(pgq) = report.pgq_supported {
        rows.push((
            "sql/pgq",
            if pgq { "supported" } else { "unsupported" }.to_string(),
        ));
    }
    rows.push((
        "latency",
        format!("{} (ping round trip)", format_latency(report.latency)),
    ));
    rows.push(("status", "ok".to_string()));
    out.kv_block(&rows);
}

fn format_latency(latency: Duration) -> String {
    format!("{:.3} ms", latency.as_secs_f64() * 1000.0)
}

fn read_stdin_string() -> Result<String, Failure> {
    let mut text = String::new();
    io::stdin().read_to_string(&mut text).map_err(|error| {
        Failure::io(
            voyager_ogm::ErrorCode::IoError,
            format!("cannot read stdin: {error}"),
        )
        .with_text_message(format!("error: cannot read stdin: {error}"))
    })?;
    Ok(text)
}

pub(crate) fn read_input(input: &str) -> Result<String, Failure> {
    if input == "-" {
        read_stdin_string()
    } else {
        fs::read_to_string(input).map_err(|error| {
            Failure::io(
                voyager_ogm::ErrorCode::InvalidPath,
                format!("cannot read '{input}': {error}"),
            )
            .with_text_message(format!("error: cannot read '{input}': {error}"))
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
                return Err(
                    Failure::new(EXIT_USAGE, voyager_ogm::ErrorCode::InvalidInput, msg)
                        .with_text_message(format!("{msg} (INVALID_INPUT)")),
                );
            }
            let text = read_stdin_string()?;
            ensure_non_empty_input(text, "<stdin>")
        }
    }
}

fn ensure_non_empty_input(text: String, label: &str) -> Result<(String, Option<PathBuf>), Failure> {
    if text.trim().is_empty() {
        let msg = format!("{label} is empty; pass a Query Spec JSON document or a file path");
        return Err(Failure::new(
            EXIT_USAGE,
            voyager_ogm::ErrorCode::InvalidInput,
            msg.clone(),
        )
        .with_text_message(format!("{msg} (INVALID_INPUT)")));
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
    let driver_params = literal_map_to_driver_params(parameters).map_err(|error| {
        Failure::new(EXIT_INVALID_SPEC, error.code(), error.to_string())
            .with_text_message(format!("{error} ({})", error.code()))
    })?;
    let sorted: std::collections::BTreeMap<String, ParamValue> =
        driver_params.into_iter().collect();
    let mut object = Map::new();
    for (name, value) in sorted {
        object.insert(name, value.to_json_value());
    }
    Ok(Value::Object(object))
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
    use super::*;
    use serde_json::json;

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
        assert_eq!(failure.code, EXIT_CHECK);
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
        assert_eq!(failure.code, EXIT_CHECK);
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
            assert_eq!(postgres_probe_dialect(&parsed), expected_dialect, "{uri}");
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
        assert_eq!(failure.code, EXIT_INVALID_SPEC);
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
            }],
            vec![],
            None,
            None,
            None,
        );
        let p_ident = builder.ident("p");
        builder.select_expr(p_ident, None::<String>);
        let clause_failure = validate_builder(builder).expect_err("try_build failure");
        assert_eq!(clause_failure.code, EXIT_INVALID_SPEC);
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
        assert_eq!(failure.code, EXIT_CHECK);
        assert_eq!(failure.error_code, voyager_ogm::ErrorCode::Timeout);
        assert!(
            failure.message.contains("doctor: ping failed:"),
            "{}",
            failure.message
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
        assert_eq!(failure.code, EXIT_CHECK);
        assert_ne!(
            failure.error_code,
            voyager_ogm::ErrorCode::ConnectionFailed,
            "should preserve non-default driver error code, got {:?}",
            failure.error_code
        );
        assert!(
            failure.message.starts_with("doctor: "),
            "{}",
            failure.message
        );
    }
}
