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

mod config_cmd;
mod logging;
mod migrate;

use clap::{Parser, Subcommand, ValueEnum};
use serde_json::{Map, Value};

use voyager_drivers::introspect::{DEFAULT_SAMPLE_SIZE, GraphSchema, IntrospectOptions};
use voyager_drivers::uri::{DatabaseProtocol, ParsedUri};
use voyager_drivers::{Auth, ParamValue, literal_map_to_driver_params};
use voyager_ogm::Dialect;
use voyager_ogm::ast::LiteralValue;
use voyager_ogm::spec::{SpecCompileOptions, build_query, compile};

/// Exit code for a successful command.
const EXIT_SUCCESS: u8 = 0;
/// Exit code for an invalid Query Spec document or a rejected compilation.
const EXIT_INVALID_SPEC: u8 = 1;
/// Exit code for a failed connection, check or catalog query (doctor, introspect).
const EXIT_CHECK: u8 = 3;
/// Exit code for an input/output error.
const EXIT_IO: u8 = 4;
/// Exit code for an engine that `introspect` does not support.
const EXIT_UNSUPPORTED: u8 = 5;

const EXIT_HELP: &str = "\
Exit codes:
  0  success
  1  invalid Query Spec document or rejected compilation (compile, validate)
  2  usage error
  3  connection, check or catalog query failure (doctor, introspect)
  4  input/output error (cannot read the spec file or stdin)
  5  engine not supported by introspect (Apache AGE, DuckDB, PostgreSQL without SQL/PGQ)";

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

    #[command(subcommand)]
    command: Commands,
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
        #[arg(long, env = "VOYAGER_URI", required_unless_present_any = ["profile", "env_file"])]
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
        /// Query Spec v1 JSON file, or `-` to read from stdin
        input: String,

        /// Target dialect (cypher, falkordb, age, iso_gql, sql_pgq, duck_pgq, and aliases)
        #[arg(short, long, value_name = "DIALECT")]
        dialect: Option<String>,

        /// Output format (overrides `[ui] format`)
        #[arg(short, long, value_enum)]
        format: Option<OutputFormat>,

        /// Print the parameters to stderr after the statement (text format only)
        #[arg(long)]
        show_params: bool,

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
                      ({\"spec\": ...}) from a file or `-` for stdin. Exits 0 silently when valid; \
                      on failure prints `<json-pointer>: <message> (<CODE>)` to stderr and exits 1. \
                      Pass --check-expected on a spec vector envelope to compare compiled output or \
                      expected errors against the vector's `expected` field.",
        after_help = EXIT_HELP
    )]
    Validate {
        /// Query Spec v1 JSON file, or `-` to read from stdin
        input: String,

        /// Compare compiled output or validation errors against the vector's `expected` field
        #[arg(long)]
        check_expected: bool,
    },

    /// Manage versioned schema migrations and report live schema drift
    #[command(after_help = EXIT_HELP)]
    Migrate(migrate::MigrateArgs),

    /// Initialize a starter voyager.toml (or [tool.voyager] in pyproject.toml)
    #[command(after_help = EXIT_HELP)]
    Init(config_cmd::InitArgs),

    /// Inspect resolved project configuration with secrets redacted
    #[command(after_help = EXIT_HELP)]
    Config(config_cmd::ConfigArgs),

    /// Manage trust for executing `[project] schema_command`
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
            Commands::Compile { format, .. } | Commands::Introspect { format, .. } => *format,
            Commands::Migrate(args) => args.output_format(),
            Commands::Init(args) => args.format,
            Commands::Config(args) => args.output_format(),
            Commands::Trust(args) => args.format,
            Commands::Doctor { .. } | Commands::Validate { .. } => Some(OutputFormat::Text),
        }
    }
}

fn resolve_ui_settings(env_file: Option<&PathBuf>) -> (OutputFormat, bool) {
    use std::io::IsTerminal as _;
    let stderr_is_tty = io::stderr().is_terminal();
    let no_color_env = env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty());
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
    let use_color = cfg.as_ref().map_or_else(
        || stderr_is_tty && !no_color_env,
        |c| c.ui.color && !no_color_env,
    );
    (format, use_color)
}

#[tokio::main]
pub(crate) async fn main() -> ExitCode {
    let cli = Cli::parse();
    let (ui_format, ui_color) = resolve_ui_settings(cli.env_file.as_ref());
    let output_format = cli.cli_output_format().unwrap_or(ui_format);
    logging::init_cli_logging(
        cli.verbose,
        cli.quiet,
        ui_color,
        output_format == OutputFormat::Json,
    );

    match run(cli, ui_format).await {
        Ok(()) => ExitCode::from(EXIT_SUCCESS),
        Err(failure) => {
            match output_format {
                OutputFormat::Text => eprintln!("{}", failure.text()),
                OutputFormat::Json => eprintln!("{}", render_json(&failure.to_json_value())),
            }
            ExitCode::from(failure.code)
        }
    }
}

async fn run(cli: Cli, ui_format: OutputFormat) -> Result<(), Failure> {
    let env_file = cli.env_file;
    let quiet = cli.quiet;
    match cli.command {
        Commands::Doctor {
            uri,
            username,
            password_env,
            profile,
        } => run_doctor(uri, username, password_env, profile, env_file, quiet).await,
        Commands::Introspect {
            uri,
            profile,
            format,
            username,
            password_env,
            sample_size,
        } => {
            run_introspect(IntrospectRequest {
                uri,
                profile,
                format: format.unwrap_or(ui_format),
                username,
                password_env,
                sample_size,
                env_file,
                quiet,
            })
            .await
        }
        Commands::Compile {
            input,
            dialect,
            format,
            show_params,
            graph_name,
            optimize,
            no_optimize,
            optimization_level,
        } => run_compile(CompileRequest {
            input,
            dialect,
            format: format.unwrap_or(ui_format),
            show_params,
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
        }),
        Commands::Validate {
            input,
            check_expected,
        } => run_validate(&input, check_expected),
        Commands::Migrate(args) => migrate::run_migrate(args, env_file, ui_format, quiet).await,
        Commands::Init(args) => config_cmd::run_init(args, ui_format),
        Commands::Config(args) => config_cmd::run_config(args, env_file, ui_format, quiet),
        Commands::Trust(args) => config_cmd::run_trust(args, env_file, ui_format),
    }
}

struct CompileRequest {
    input: String,
    dialect: Option<String>,
    format: OutputFormat,
    show_params: bool,
    graph_name: Option<String>,
    optimize_flag: Option<bool>,
    optimization_level: Option<String>,
    env_file: Option<PathBuf>,
}

fn run_compile(req: CompileRequest) -> Result<(), Failure> {
    let cfg = voyager_ogm::config::load_project_config(&voyager_ogm::config::ConfigLoadOptions {
        env_file: req.env_file,
        dialect: req.dialect.clone(),
        optimize: req.optimize_flag,
        optimization_level: req.optimization_level.clone(),
        ..voyager_ogm::config::ConfigLoadOptions::default()
    })
    .map_err(|err| config_cmd::map_config_err("compile", err))?;

    let dialect = cfg.effective.dialect;
    let optimize = cfg.effective.optimize;
    let optimization_level = cfg.effective.optimization_level;
    let format = req.format;
    let show_params = req.show_params;
    let graph_name = req.graph_name.or(cfg.effective.graph_name);

    let parsed_dialect: Dialect = dialect.parse().map_err(|error: voyager_ogm::Error| {
        Failure::new(EXIT_INVALID_SPEC, error.code(), error.to_string())
            .with_text_message(format!("{error} ({})", error.code()))
            .with_context("dialect", Value::String(dialect.clone()))
            .with_context("reason", Value::String("unknown_dialect".to_string()))
    })?;
    let text = read_input(&req.input)?;
    let parsed = parse_spec_input(&text)?;
    let options = SpecCompileOptions {
        graph_name,
        optimize,
        optimization_level,
        use_cache: true,
    };

    match compile(&parsed.spec, parsed_dialect.canonical_name(), &options) {
        Ok(result) => {
            print_warnings(&result.warnings);
            let parameters = parameters_to_json(&result.compiled.parameters)?;
            match format {
                OutputFormat::Text => {
                    println!("{}", result.compiled.statement);
                    if show_params {
                        eprintln!("Parameters: {}", render_json(&parameters));
                    }
                }
                OutputFormat::Json => {
                    let mut document = Map::new();
                    document.insert(
                        "statement".to_string(),
                        Value::String(result.compiled.statement),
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
                    if !result.warnings.is_empty() {
                        document.insert(
                            "warnings".to_string(),
                            Value::Array(
                                result
                                    .warnings
                                    .iter()
                                    .map(|warning| Value::String(warning.clone()))
                                    .collect(),
                            ),
                        );
                    }
                    if parsed.unwrapped {
                        document.insert("envelope_unwrapped".to_string(), Value::Bool(true));
                    }
                    println!("{}", render_json(&Value::Object(document)));
                }
            }
            Ok(())
        }
        Err(error) => {
            print_warnings(error.warnings());
            Err(
                Failure::invalid_with_hint(&error, parsed.missing_version_and_envelope)
                    .with_context(
                        "dialect",
                        Value::String(parsed_dialect.canonical_name().to_string()),
                    ),
            )
        }
    }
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

fn run_validate(input: &str, check_expected: bool) -> Result<(), Failure> {
    let text = read_input(input)?;
    let parsed = parse_spec_input(&text)?;

    if check_expected {
        return check_vector_expected(&parsed);
    }

    validate_spec_value(&parsed.spec, parsed.missing_version_and_envelope)
}

async fn run_doctor(
    uri: Option<String>,
    username: Option<String>,
    password_env: Option<String>,
    profile: Option<String>,
    env_file: Option<PathBuf>,
    quiet: bool,
) -> Result<(), Failure> {
    let explicit_target = uri.is_some()
        || profile.is_some()
        || env::var_os("VOYAGER_URI").is_some_and(|v| !v.is_empty())
        || env::var_os("VOYAGER_PROFILE").is_some_and(|v| !v.is_empty());

    if !explicit_target && env_file.is_none() {
        if !quiet && (username.is_some() || password_env.is_some()) {
            eprintln!(
                "warning: --username and --password-env only apply to doctor --uri; ignoring them"
            );
        }
        print_build_facts();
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

    if !quiet {
        for warning in &cfg.warnings {
            eprintln!("warning: {warning}");
        }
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
                eprintln!(
                    "warning: --username and --password-env only apply to doctor --uri; ignoring them"
                );
            }
            print_build_facts();
            Ok(())
        }
        Some(target_uri) => {
            let parsed = connection_uri_with_config("doctor", &target_uri, &cfg)?;
            let report = probe_connection(&parsed).await?;
            print_connection_report(&parsed, &report);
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

struct IntrospectRequest {
    uri: Option<String>,
    profile: Option<String>,
    format: OutputFormat,
    username: Option<String>,
    password_env: Option<String>,
    sample_size: usize,
    env_file: Option<PathBuf>,
    quiet: bool,
}

async fn run_introspect(req: IntrospectRequest) -> Result<(), Failure> {
    let IntrospectRequest {
        uri,
        profile,
        format,
        username,
        password_env,
        sample_size,
        env_file,
        quiet,
    } = req;
    let cfg = voyager_ogm::config::load_project_config(&voyager_ogm::config::ConfigLoadOptions {
        env_file,
        profile,
        uri,
        username,
        password_env,
        ..voyager_ogm::config::ConfigLoadOptions::default()
    })
    .map_err(|err| config_cmd::map_config_err("introspect", err))?;

    if !quiet {
        for warning in &cfg.warnings {
            eprintln!("warning: {warning}");
        }
    }

    let target_uri = cfg.effective.uri.as_deref().ok_or_else(|| {
        config_cmd::map_config_err(
            "introspect",
            voyager_ogm::Error::ConfigError(
                "No connection URI provided: pass --uri, set VOYAGER_URI, or pass --profile"
                    .to_string(),
            ),
        )
    })?;
    let mut parsed = connection_uri_with_config("introspect", target_uri, &cfg)?;
    if let Some(ref g) = cfg.effective.graph_name
        && matches!(
            parsed.protocol,
            DatabaseProtocol::Redis | DatabaseProtocol::Postgres
        )
    {
        parsed.params.insert("graph".to_string(), g.clone());
        if parsed.protocol == DatabaseProtocol::Redis {
            parsed.database = Some(g.clone());
        }
    }
    if parsed.protocol == DatabaseProtocol::Postgres
        && cfg.effective.dialect.eq_ignore_ascii_case("age")
    {
        parsed
            .params
            .insert("dialect".to_string(), "age".to_string());
    }
    let options = IntrospectOptions { sample_size };
    let schema = voyager_drivers::introspect(&parsed, &options)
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
        })?;
    match format {
        OutputFormat::Json => println!(
            "{}",
            serde_json::to_string_pretty(&schema.to_json_value())
                .unwrap_or_else(|_| "{}".to_string())
        ),
        OutputFormat::Text => print!("{}", render_schema_text(&schema)),
    }
    Ok(())
}

/// Renders a schema as an indented text summary.
fn render_schema_text(schema: &GraphSchema) -> String {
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

fn print_build_facts() {
    println!("voyager {}", env!("CARGO_PKG_VERSION"));
    println!("voyager-ogm {}", voyager_ogm::VERSION);
    println!("driver protocol features: {}", enabled_driver_features());
    println!(
        "TLS: {}",
        if voyager_drivers::TLS_AVAILABLE {
            "enabled (rustls; bolt+s, rediss, PostgreSQL sslmode)"
        } else {
            "not built (enable the `tls` Cargo feature)"
        }
    );
    println!(
        "supported dialects: {}",
        voyager_ogm::SUPPORTED_QUERY_DIALECTS.join(", ")
    );
    println!(
        "query spec: v{} revision {}",
        voyager_ogm::spec::SPEC_VERSION,
        voyager_ogm::spec::SPEC_REVISION
    );
    println!("connection checks: run `voyager doctor --uri <URI>`");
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
    /// Non-fatal findings printed as `warning:` lines; the connection itself is healthy.
    warnings: Vec<String>,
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
    build_generic_probe_report(parsed, &mut connection, "cypher", Vec::new()).await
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
    // as a warning, since a plain postgresql:// URI does not say SQL/PGQ is wanted.
    let mut warnings = Vec::new();
    if !uses_age {
        match voyager_drivers::introspect::probe_pgq_support(&mut connection).await {
            Ok(voyager_drivers::introspect::PgqSupport::Supported) => {}
            Ok(voyager_drivers::introspect::PgqSupport::Unsupported { message, .. }) => {
                warnings.push(format!(
                    "{message}; SQL/PGQ queries will fail on this server"
                ));
            }
            Err(error) => {
                warnings.push(format!("could not check SQL/PGQ support: {error}"));
            }
        }
    }
    build_generic_probe_report(parsed, &mut connection, dialect, warnings).await
}

#[cfg(feature = "redis")]
async fn probe_redis(parsed: &ParsedUri) -> Result<ProbeReport, Failure> {
    use voyager_drivers::RedisConnection;

    let mut connection = RedisConnection::connect(parsed)
        .await
        .map_err(|error| Failure::check(error.code(), format!("doctor: {error}")))?;
    build_generic_probe_report(parsed, &mut connection, "cypher", Vec::new()).await
}

#[cfg(any(feature = "bolt", feature = "postgres", feature = "redis"))]
async fn build_generic_probe_report(
    parsed: &ParsedUri,
    connection: &mut impl voyager_drivers::AsyncConnection,
    dialect: &'static str,
    warnings: Vec<String>,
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

fn print_connection_report(parsed: &ParsedUri, report: &ProbeReport) {
    println!("endpoint: {}", parsed.socket_addr());
    if let Some(database) = &parsed.database {
        println!("database: {database}");
    }
    println!("protocol: {}", report.protocol);
    println!(
        "server version: {}",
        report.server_version.as_deref().unwrap_or("unavailable")
    );
    println!("dialect: {}", report.dialect);
    println!(
        "latency: {} (ping round trip)",
        format_latency(report.latency)
    );
    for warning in &report.warnings {
        eprintln!("warning: {warning}");
    }
    println!("status: ok");
}

fn format_latency(latency: Duration) -> String {
    format!("{:.3} ms", latency.as_secs_f64() * 1000.0)
}

fn read_input(input: &str) -> Result<String, Failure> {
    if input == "-" {
        let mut text = String::new();
        io::stdin().read_to_string(&mut text).map_err(|error| {
            Failure::io(
                voyager_ogm::ErrorCode::IoError,
                format!("cannot read stdin: {error}"),
            )
            .with_text_message(format!("error: cannot read stdin: {error}"))
        })?;
        Ok(text)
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

fn print_warnings(warnings: &[String]) {
    for warning in warnings {
        eprintln!("warning: {warning}");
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
