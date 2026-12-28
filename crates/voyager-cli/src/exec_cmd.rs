//! `voyager exec` and `voyager explain`.
//!
//! Both commands accept exactly one input mode: a raw query (positional or
//! `--file`), a Query Spec document (`--spec`), or the JSON emitted by
//! `voyager compile -f json` (`--compiled`). Ambiguous or empty invocations are
//! usage errors and are never guessed.

use std::collections::HashMap;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use clap::{Args, ValueEnum};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use voyager_drivers::{
    AsyncConnection, CancelHandle, CompiledQueryDriverExt, ConnectOptions, DatabaseProtocol,
    ExecuteOptions, NativeClient, ParamValue, ParsedUri, ResultMode, ResultStream, ServerInfo,
    StreamOptions,
};
use voyager_ogm::CompiledQuery;
use voyager_ogm::ast::{ExecutionMode, LiteralValue};
use voyager_ogm::governance::{
    BoundParamSafety, CompiledMetadata, CopyStreamingKind, GovernanceTarget, ParamSafetyLookup,
    StatementClass, StatementVerdict, Strictness, classify_compiled, classify_statement,
    evaluate_policy,
};
use voyager_ogm::schema_diff::EngineTarget;
use voyager_ogm::spec::SpecCompileOptions;

use crate::OutputFormat;
use crate::column_types::ColumnTypeTracker;
pub(crate) use crate::connection::ConnectionArgs;
use crate::error::Failure;
use crate::output::OutputWriter;

const EXEC_TABLE_HINT: &str = "cells truncated; use --format json or --output <file>";

/// Query output format for `exec` and `explain`.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub(crate) enum QueryFormat {
    /// Aligned text table (buffered up to the row cap)
    Table,
    /// One JSON document with columns, rows and a `truncated` flag
    Json,
    /// One JSON object per row
    Jsonl,
    /// Comma-separated values with a header row
    Csv,
}

#[derive(Args, Debug)]
pub(crate) struct ExecArgs {
    #[command(flatten)]
    input: QueryInputArgs,
    #[command(flatten)]
    connection: ConnectionArgs,
    #[command(flatten)]
    guardrails: GuardrailArgs,
    #[command(flatten)]
    output: ExecOutputArgs,

    /// Engine profile used when compiling `--spec` input (or detected from the connection when omitted)
    #[arg(long, value_name = "ENGINE")]
    engine: Option<String>,
    /// Server version for version-gated engine guards in MAJOR.MINOR.PATCH digits with optional leading v (for example 4.24.0 or v6.0.4); requires --engine
    #[arg(long, value_name = "VERSION", requires = "engine")]
    engine_version: Option<String>,
}

#[derive(Args, Debug)]
pub(crate) struct ShellArgs {
    #[command(flatten)]
    pub(crate) connection: ConnectionArgs,
    #[command(flatten)]
    pub(crate) guardrails: GuardrailArgs,

    /// Initial result format (`table` by default; independent of `[ui] format`)
    #[arg(short, long, value_enum)]
    pub(crate) format: Option<QueryFormat>,

    /// Initial row cap (0 disables it, as does `[defaults] limit = 0`; default is `[defaults] limit`)
    #[arg(long, value_name = "N")]
    pub(crate) limit: Option<u64>,

    /// Per-query execution timeout (for example 500ms, 5s, 2m)
    #[arg(long, value_name = "DURATION")]
    pub(crate) timeout: Option<String>,

    /// Enable automatic schema refresh after schema-changing statements
    #[arg(long, overrides_with = "no_auto_refresh")]
    pub(crate) auto_refresh: bool,

    /// Disable automatic schema refresh (overrides `[shell] auto_refresh`)
    #[arg(long, overrides_with = "auto_refresh")]
    pub(crate) no_auto_refresh: bool,
}

impl ShellArgs {
    #[cfg(feature = "shell")]
    pub(crate) fn initial_format(&self) -> QueryFormat {
        self.format.unwrap_or(QueryFormat::Table)
    }

    #[cfg(feature = "shell")]
    pub(crate) fn auto_refresh_override(&self) -> Option<bool> {
        if self.auto_refresh {
            Some(true)
        } else if self.no_auto_refresh {
            Some(false)
        } else {
            None
        }
    }

    /// Startup failures honour `-f json`; without `-f` the project's `[ui] format`
    /// applies as for other commands. The session writer follows `:format` from
    /// `initial_format()` onward.
    pub(crate) fn output_format(&self) -> Option<OutputFormat> {
        self.format.map(query_format_output)
    }
}

#[derive(Args, Debug)]
pub(crate) struct ExplainArgs {
    #[command(flatten)]
    input: QueryInputArgs,
    #[command(flatten)]
    connection: ConnectionArgs,
    #[command(flatten)]
    guardrails: GuardrailArgs,
    /// Engine profile used when compiling `--spec` input (or detected from the connection when omitted)
    #[arg(long, value_name = "ENGINE")]
    engine: Option<String>,
    /// Server version for version-gated engine guards in MAJOR.MINOR.PATCH digits with optional leading v (for example 4.24.0 or v6.0.4); requires --engine
    #[arg(long, value_name = "VERSION", requires = "engine")]
    engine_version: Option<String>,
    /// Print the plan with PROFILE / EXPLAIN ANALYZE / GRAPH.PROFILE (executes the statement)
    #[arg(long)]
    analyze: bool,
    /// Query plan output format
    #[arg(short, long, value_enum)]
    format: Option<QueryFormat>,
    /// Write the plan to a file atomically instead of stdout
    #[arg(short, long, value_name = "FILE")]
    output: Option<PathBuf>,
    /// Execution timeout (for example 500ms, 5s, 2m)
    #[arg(long, value_name = "DURATION")]
    timeout: Option<String>,
}

#[derive(Args, Debug)]
#[command(group(
    clap::ArgGroup::new("input_mode")
        .required(true)
        .multiple(false)
        .args(["query", "file", "spec", "compiled"])
))]
struct QueryInputArgs {
    /// Raw query text to run as-is, or `-` to read it from stdin
    #[arg(value_name = "QUERY")]
    query: Option<String>,

    /// Read the raw query from a file, or `-` for stdin
    #[arg(long, value_name = "FILE", conflicts_with_all = ["query", "spec", "compiled"])]
    file: Option<String>,

    /// Read a Query Spec v1 JSON document and compile it with the project dialect
    #[arg(long, value_name = "FILE", conflicts_with_all = ["query", "file", "compiled"])]
    spec: Option<String>,

    /// Read the JSON produced by `voyager compile -f json`, or `-` for stdin
    #[arg(long, value_name = "FILE", conflicts_with_all = ["query", "file", "spec"])]
    compiled: Option<String>,

    /// Query parameters as a JSON object; merged over compiler literal parameters
    #[arg(long, value_name = "JSON", conflicts_with = "params_file")]
    params: Option<String>,

    /// Read query parameters from a JSON file, or `-` for stdin
    #[arg(long, value_name = "FILE", conflicts_with = "params")]
    params_file: Option<String>,
}

/// Per-invocation guardrail flags shared by `exec`, `explain` and `shell`.
#[derive(Args, Debug, Default, Clone, Copy)]
pub(crate) struct GuardrailArgs {
    /// Enforce read-only access (wire-level where supported, client-side mutation rejection on FalkorDB over Bolt and on any Bolt server whose product is not positively recognised as Neo4j or Memgraph; can only tighten a read-only profile)
    #[arg(long)]
    pub(crate) read_only: bool,

    /// Allow destructive clauses on a protected profile (including raw --analyze)
    #[arg(long)]
    pub(crate) allow_destructive: bool,
}

#[derive(Args, Debug)]
struct ExecOutputArgs {
    /// Output format (overrides `[ui] format`)
    #[arg(short, long, value_enum)]
    format: Option<QueryFormat>,

    /// Write output to a file atomically instead of stdout (no row cap unless --limit is explicit)
    #[arg(short, long, value_name = "FILE")]
    output: Option<PathBuf>,

    /// Maximum rows to write (0 disables the cap; default is `[defaults] limit`, where 0 also means no cap)
    #[arg(long, value_name = "N", conflicts_with = "all")]
    limit: Option<u64>,

    /// Disable the stdout row cap
    #[arg(long, conflicts_with = "limit")]
    all: bool,

    /// Execution timeout (for example 500ms, 5s, 2m)
    #[arg(long, value_name = "DURATION")]
    timeout: Option<String>,
}

impl ExecArgs {
    pub(crate) fn output_format(&self) -> Option<OutputFormat> {
        self.output.format.map(query_format_output)
    }
}

impl ExplainArgs {
    pub(crate) fn output_format(&self) -> Option<OutputFormat> {
        self.format.map(query_format_output)
    }
}

pub(crate) const fn query_format_output(format: QueryFormat) -> OutputFormat {
    match format {
        QueryFormat::Json => OutputFormat::Json,
        QueryFormat::Table | QueryFormat::Jsonl | QueryFormat::Csv => OutputFormat::Text,
    }
}

#[derive(Debug)]
pub(crate) struct ResolvedInput {
    pub(crate) statement: String,
    pub(crate) params: HashMap<String, ParamValue>,
    pub(crate) compiled: Option<CompiledQuery>,
}

pub(crate) struct ResolvedConnection {
    pub(crate) cfg: voyager_ogm::config::ResolvedVoyagerConfig,
    pub(crate) parsed: ParsedUri,
    pub(crate) read_only: bool,
}

pub(crate) fn request_active_cancel() -> bool {
    let slot = active_cancel();
    let handle = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    match handle {
        Some(handle) => {
            handle.cancel();
            true
        }
        None => false,
    }
}

fn active_cancel() -> &'static Mutex<Option<CancelHandle>> {
    static ACTIVE: OnceLock<Mutex<Option<CancelHandle>>> = OnceLock::new();
    ACTIVE.get_or_init(|| Mutex::new(None))
}

/// Whether the interactive shell currently owns Ctrl-C handling.
///
/// The process signal handler cancels an active query first; when no query is
/// running it exits for one-shot commands but must leave the shell at its prompt.
static SHELL_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(feature = "shell")]
pub(crate) fn set_shell_active(active: bool) {
    SHELL_ACTIVE.store(active, std::sync::atomic::Ordering::SeqCst);
}

pub(crate) fn shell_active() -> bool {
    SHELL_ACTIVE.load(std::sync::atomic::Ordering::SeqCst)
}

pub(crate) struct ActiveCancelGuard;

impl ActiveCancelGuard {
    pub(crate) fn install(handle: CancelHandle) -> Self {
        *active_cancel()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(handle);
        Self
    }
}

impl Drop for ActiveCancelGuard {
    fn drop(&mut self) {
        *active_cancel()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

/// Structured failure for Ctrl-C cancellation.
pub(crate) fn cancellation_failure(command: &str) -> Failure {
    Failure::new(voyager_ogm::ErrorCode::Cancelled, "cancelled by user").with_command(command)
}

/// Runs a command future under a fresh active cancel handle, so Ctrl-C during
/// connect or handshake aborts promptly and reports `CANCELLED`.
pub(crate) async fn run_with_cancel<T, F>(command: &str, future: F) -> Result<T, Failure>
where
    F: std::future::Future<Output = Result<T, Failure>>,
{
    let cancel = CancelHandle::new();
    let _active = ActiveCancelGuard::install(cancel.clone());
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(cancellation_failure(command)),
        result = future => result,
    }
}

/// Wire-protocol label shared by every JSON reporting surface.
pub(crate) fn protocol_label(protocol: DatabaseProtocol) -> &'static str {
    match protocol {
        DatabaseProtocol::Bolt => "bolt",
        DatabaseProtocol::Postgres => "postgres",
        DatabaseProtocol::Redis => "redis",
        DatabaseProtocol::DuckDb => "duckdb",
        _ => "unknown",
    }
}

/// Server-product label from the handshake when available, else from the protocol.
pub(crate) fn engine_product(
    protocol: DatabaseProtocol,
    uses_age: bool,
    info: Option<&ServerInfo>,
) -> &'static str {
    if uses_age {
        return "age";
    }
    if let Some(product) = info.and_then(|info| info.product.as_deref()) {
        let product = product.to_ascii_lowercase();
        if product.contains("neo4j") {
            return "neo4j";
        }
        if product.contains("memgraph") {
            return "memgraph";
        }
        if product.contains("falkor") {
            return "falkordb";
        }
        if product.contains("age") {
            return "age";
        }
        if product.contains("postgres") {
            return "postgresql";
        }
        if product.contains("duckdb") {
            return "duckdb";
        }
    }
    match protocol {
        DatabaseProtocol::Bolt => "neo4j",
        DatabaseProtocol::Postgres => "postgresql",
        DatabaseProtocol::Redis => "falkordb",
        DatabaseProtocol::DuckDb => "duckdb",
        _ => "unknown",
    }
}

fn is_connect_handshake_timeout(error: &voyager_drivers::NetError) -> bool {
    matches!(
        error,
        voyager_drivers::NetError::Timeout(message)
            if message.starts_with("Connection or handshake")
    )
}

async fn server_info_with_retry(
    client: &NativeClient,
) -> Result<ServerInfo, voyager_drivers::NetError> {
    match client.server_info().await {
        // A connection that stalls during the Bolt handshake has not sent the
        // statement yet; retry once on a fresh pooled connection.
        Err(error) if is_connect_handshake_timeout(&error) => {
            tokio::time::sleep(Duration::from_millis(100)).await;
            client.server_info().await
        }
        other => other,
    }
}

async fn standard_conforming_strings_with_retry(
    client: &NativeClient,
) -> Result<bool, voyager_drivers::NetError> {
    match client.standard_conforming_strings().await {
        Err(error) if is_connect_handshake_timeout(&error) => {
            tokio::time::sleep(Duration::from_millis(100)).await;
            client.standard_conforming_strings().await
        }
        other => other,
    }
}

pub(crate) async fn run_exec(
    args: ExecArgs,
    env_file: Option<PathBuf>,
    out: &OutputWriter,
) -> Result<(), Failure> {
    let format = args
        .output
        .format
        .unwrap_or_else(|| match out.settings().format {
            OutputFormat::Json => QueryFormat::Json,
            OutputFormat::Text => QueryFormat::Table,
        });
    let explicit_engine = args
        .engine
        .as_deref()
        .map(|raw| parse_engine_target("exec", raw))
        .transpose()?;
    let explicit_engine_version = args.engine_version.as_deref();
    if let Some(version) = explicit_engine_version {
        validate_engine_version_arg("exec", version)?;
    }
    let resolved = resolve_connection("exec", &args.connection, &args.guardrails, env_file, out)?;
    let can_detect_version = matches!(
        resolved.parsed.protocol,
        DatabaseProtocol::Bolt | DatabaseProtocol::Redis
    );
    let (input, parsed_spec) = resolve_input_with_spec(
        "exec",
        &args.input,
        &resolved.cfg,
        out,
        explicit_engine,
        explicit_engine_version,
        can_detect_version,
    )?;
    enforce_exec_governance(&resolved, &input)?;
    if resolved.parsed.protocol == voyager_drivers::DatabaseProtocol::DuckDb {
        return Err(Failure::new(
            voyager_ogm::ErrorCode::UnsupportedFeature,
            "DuckDB is embedded and is not reachable over a network URI",
        )
        .with_command("exec"));
    }

    let timeout = args
        .output
        .timeout
        .as_deref()
        .map(parse_duration)
        .transpose()?;
    let cap = row_cap(
        args.output.limit,
        args.output.all,
        args.output.output.is_some(),
        resolved.cfg.effective.limit,
    );
    // Validate and create the destination before executing anything so a bad path
    // cannot run (or mutate) the database first.
    let mut sink = RowSink::new_for("exec", args.output.output.as_deref())
        .map_err(|error| io_failure("exec", args.output.output.as_deref(), error))?;

    let client = NativeClient::new_with_options(
        &resolved.parsed.raw,
        None,
        ConnectOptions::new()
            .with_age(connection_uses_age(&resolved))
            .with_database(connect_database(&resolved))
            .with_read_only(resolved.read_only),
    )
    .map_err(|error| net_failure("exec", error))?;

    let cancel = CancelHandle::new();
    let _active = ActiveCancelGuard::install(cancel.clone());
    let spec_needs_info = needs_spec_engine_detection(
        &resolved,
        explicit_engine,
        explicit_engine_version,
        parsed_spec.as_ref(),
    );
    let wants_server_info =
        spec_needs_info || resolved.parsed.protocol == voyager_drivers::DatabaseProtocol::Bolt;
    let mut post_connect_info: Option<ServerInfo> = None;
    if wants_server_info {
        let info = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let _ = client.close().await;
                return Err(cancellation_failure("exec"));
            }
            info = server_info_with_retry(&client) => match info {
                Ok(info) => info,
                Err(error) => {
                    let _ = client.close().await;
                    return Err(net_failure("exec", error));
                }
            },
        };
        if spec_needs_info
            && let Some(parsed_spec) = parsed_spec.as_ref()
            && let Err(failure) = validate_post_connect_spec(
                "exec",
                &resolved,
                parsed_spec,
                out,
                explicit_engine,
                explicit_engine_version,
                PostConnectServerInfo::known(&info),
            )
        {
            let _ = client.close().await;
            return Err(failure);
        }
        post_connect_info = Some(info);
    }
    if resolved.parsed.protocol == voyager_drivers::DatabaseProtocol::Postgres {
        let standard_conforming_strings = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let _ = client.close().await;
                return Err(cancellation_failure("exec"));
            }
            value = standard_conforming_strings_with_retry(&client) => match value {
                Ok(value) => value,
                Err(error) => {
                    let _ = client.close().await;
                    return Err(net_failure("exec", error));
                }
            },
        };
        if !standard_conforming_strings {
            let target = governance_target_with_engine(
                &resolved,
                post_connect_info
                    .as_ref()
                    .and_then(|info| info.product.as_deref()),
                false,
            );
            let enforced = read_only_server_enforced(&resolved, target);
            if let Err(failure) =
                enforce_exec_governance_with_target(&resolved, &input, target, enforced)
            {
                let _ = client.close().await;
                return Err(failure);
            }
        }
    } else if resolved.parsed.protocol == voyager_drivers::DatabaseProtocol::Bolt {
        let product = post_connect_info
            .as_ref()
            .and_then(|info| info.product.as_deref());
        let target = governance_target_with_engine(&resolved, product, true);
        let enforced = !matches!(
            target,
            GovernanceTarget::CypherFalkorDb | GovernanceTarget::CypherBoltAmbiguous
        );
        if let Err(failure) =
            enforce_exec_governance_with_target(&resolved, &input, target, enforced)
        {
            let _ = client.close().await;
            return Err(failure);
        }
    }

    let mut exec_options = ExecuteOptions::default().with_cancel(cancel.clone());
    if let Some(timeout) = timeout {
        exec_options = exec_options.with_timeout(timeout);
    }
    if resolved.read_only {
        exec_options = exec_options.with_read_only(true);
    }

    // The output cap is not a wire fetch size: a large --limit keeps the same
    // safe pull size and reads further chunks. Drivers also clamp defensively.
    let fetch_size = cap
        .and_then(|cap| usize::try_from(cap).ok())
        .filter(|cap| *cap > 0)
        .map(|rows| rows.min(voyager_drivers::MAX_STREAM_FETCH_SIZE))
        .unwrap_or(voyager_drivers::DEFAULT_STREAM_FETCH_SIZE);
    let open_stream = async {
        match client
            .stream_with_options(
                &input.statement,
                &input.params,
                StreamOptions::new(fetch_size),
                &exec_options,
            )
            .await
        {
            // A connection that stalls during the Bolt handshake has not sent
            // the statement yet; retry once on a fresh pooled connection.
            Err(error) if is_connect_handshake_timeout(&error) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                client
                    .stream_with_options(
                        &input.statement,
                        &input.params,
                        StreamOptions::new(fetch_size),
                        &exec_options,
                    )
                    .await
            }
            other => other,
        }
    };
    let mut stream = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(cancellation_failure("exec")),
        stream = open_stream => stream
            .map_err(|error| net_failure_with_statement("exec", error, &input.statement))?,
    };
    // Report the product from the connection that opened the statement stream,
    // not from a separate pre-flight connection that can stall or fail.
    let server_info = stream.server_info();
    let meta = ExecutionMeta {
        engine: engine_product(
            resolved.parsed.protocol,
            connection_uses_age(&resolved),
            Some(&server_info),
        ),
        protocol: protocol_label(resolved.parsed.protocol),
    };

    let result = write_rows_with_meta(
        &mut stream,
        format,
        cap,
        &input.statement,
        out,
        &mut sink,
        &meta,
    )
    .await;
    let _ = stream.close().await;
    let _ = client.close().await;
    result
}

pub(crate) async fn run_explain(
    args: ExplainArgs,
    env_file: Option<PathBuf>,
    out: &OutputWriter,
) -> Result<(), Failure> {
    let format = args.format.unwrap_or_else(|| match out.settings().format {
        OutputFormat::Json => QueryFormat::Json,
        OutputFormat::Text => QueryFormat::Table,
    });
    let explicit_engine = args
        .engine
        .as_deref()
        .map(|raw| parse_engine_target("explain", raw))
        .transpose()?;
    let explicit_engine_version = args.engine_version.as_deref();
    if let Some(version) = explicit_engine_version {
        validate_engine_version_arg("explain", version)?;
    }
    let resolved =
        resolve_connection("explain", &args.connection, &args.guardrails, env_file, out)?;
    let can_detect_version = matches!(
        resolved.parsed.protocol,
        DatabaseProtocol::Bolt | DatabaseProtocol::Redis
    );
    let (input, parsed_spec) = resolve_input_with_spec(
        "explain",
        &args.input,
        &resolved.cfg,
        out,
        explicit_engine,
        explicit_engine_version,
        can_detect_version,
    )?;
    enforce_analyze_governance(&resolved, "explain", &input, args.analyze)?;

    let timeout = args.timeout.as_deref().map(parse_duration).transpose()?;
    let mut sink = RowSink::new_for("explain", args.output.as_deref())
        .map_err(|error| io_failure("explain", args.output.as_deref(), error))?;
    let cancel = CancelHandle::new();
    let _active = ActiveCancelGuard::install(cancel.clone());
    let mut options = ExecuteOptions::default().with_cancel(cancel.clone());
    if let Some(timeout) = timeout {
        options = options.with_timeout(timeout);
    }
    if resolved.read_only {
        options = options.with_read_only(true);
    }

    let spec_check = if needs_spec_engine_detection(
        &resolved,
        explicit_engine,
        explicit_engine_version,
        parsed_spec.as_ref(),
    ) {
        parsed_spec.as_ref().map(|parsed| SpecEngineCheck {
            parsed,
            out,
            explicit_engine,
            explicit_engine_version,
        })
    } else {
        None
    };
    let plan_result = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(cancellation_failure("explain")),
        result = explain_plan_with_spec(
            &resolved,
            &input,
            args.analyze,
            &options,
            spec_check,
        ) => result?,
    };
    let plan = normalize_plan(plan_result.plan);
    let mut payload = Map::new();
    payload.insert(
        "engine".to_string(),
        Value::String(
            engine_product(
                resolved.parsed.protocol,
                connection_uses_age(&resolved),
                Some(&plan_result.server_info),
            )
            .to_string(),
        ),
    );
    payload.insert(
        "protocol".to_string(),
        Value::String(protocol_label(resolved.parsed.protocol).to_string()),
    );
    payload.insert(
        "mode".to_string(),
        Value::String(if args.analyze { "profile" } else { "explain" }.to_string()),
    );
    payload.insert(
        "statement".to_string(),
        Value::String(voyager_drivers::redact::redact_uri_credentials(
            &input.statement,
        )),
    );
    payload.insert("plan".to_string(), plan.clone());

    match format {
        QueryFormat::Json => {
            let mut document = payload;
            document.insert("warnings".to_string(), Value::Array(out.warning_values()));
            write_sink(
                &mut sink,
                &format!("{}\n", crate::render_json(&Value::Object(document))),
            )?;
        }
        QueryFormat::Jsonl => {
            write_sink(
                &mut sink,
                &format!("{}\n", crate::render_json(&Value::Object(payload))),
            )?;
        }
        QueryFormat::Csv => {
            let rows = plan_rows(&plan);
            let mut text = String::from("plan\n");
            for row in rows {
                text.push_str(&csv_field(&row));
                text.push('\n');
            }
            write_sink(&mut sink, &text)?;
        }
        QueryFormat::Table => {
            let rows = plan_rows(&plan);
            let mut text = String::new();
            for row in rows {
                text.push_str(&row);
                text.push('\n');
            }
            write_sink(&mut sink, &text)?;
        }
    }
    sink.commit().map_err(|error| sink_error(&sink, error))?;
    Ok(())
}

pub(crate) fn io_failure(command: &str, path: Option<&Path>, error: io::Error) -> Failure {
    let code = match error.kind() {
        io::ErrorKind::NotFound
        | io::ErrorKind::NotADirectory
        | io::ErrorKind::IsADirectory
        | io::ErrorKind::PermissionDenied
        | io::ErrorKind::InvalidInput => voyager_ogm::ErrorCode::InvalidPath,
        _ => voyager_ogm::ErrorCode::IoError,
    };
    let message = match path {
        Some(path) => format!("cannot write output '{}': {error}", path.display()),
        None => format!("cannot write output: {error}"),
    };
    let failure = Failure::new(code, message).with_command(command);
    match path {
        Some(path) => failure.with_context("path", Value::String(path.display().to_string())),
        None => failure,
    }
}

pub(crate) fn resolve_connection(
    command: &str,
    connection: &ConnectionArgs,
    guardrails: &GuardrailArgs,
    env_file: Option<PathBuf>,
    out: &OutputWriter,
) -> Result<ResolvedConnection, Failure> {
    let target = crate::connection::resolve_connection(command, connection, env_file, out)?;
    let read_only = target.cfg.effective.read_only || guardrails.read_only;
    let mut cfg = target.cfg;
    if guardrails.allow_destructive {
        cfg.effective.allow_destructive = true;
    }
    Ok(ResolvedConnection {
        cfg,
        parsed: target.parsed,
        read_only,
    })
}

#[cfg(test)]
fn resolve_input(
    command: &str,
    input: &QueryInputArgs,
    cfg: &voyager_ogm::config::ResolvedVoyagerConfig,
    out: &OutputWriter,
) -> Result<ResolvedInput, Failure> {
    resolve_input_with_spec(command, input, cfg, out, None, None, false)
        .map(|(resolved, _)| resolved)
}

fn resolve_input_with_spec(
    command: &str,
    input: &QueryInputArgs,
    cfg: &voyager_ogm::config::ResolvedVoyagerConfig,
    out: &OutputWriter,
    engine: Option<EngineTarget>,
    engine_version: Option<&str>,
    can_detect_version: bool,
) -> Result<(ResolvedInput, Option<crate::ParsedSpecInput>), Failure> {
    let mut stdin_consumed = false;

    if let Some(query) = &input.query {
        if query.trim().is_empty() {
            return Err(usage_error("the query is empty; pass query text or --file"));
        }
        if query == "-" {
            stdin_consumed = true;
            let text = crate::read_input(query)?;
            if text.trim().is_empty() {
                return Err(usage_error(
                    "stdin is empty; pass query text, --file, or pipe SQL on stdin",
                ));
            }
            let params = read_user_params(input, &mut stdin_consumed)?;
            return Ok((
                ResolvedInput {
                    statement: text,
                    params,
                    compiled: None,
                },
                None,
            ));
        }
        let params = read_user_params(input, &mut stdin_consumed)?;
        return Ok((
            ResolvedInput {
                statement: query.clone(),
                params,
                compiled: None,
            },
            None,
        ));
    }
    if let Some(file) = &input.file {
        if file == "-" {
            stdin_consumed = true;
        }
        let text = crate::read_input(file)?;
        if text.trim().is_empty() {
            return Err(usage_error(
                "the query file is empty; pass query text or --file",
            ));
        }
        let params = read_user_params(input, &mut stdin_consumed)?;
        return Ok((
            ResolvedInput {
                statement: text,
                params,
                compiled: None,
            },
            None,
        ));
    }
    if let Some(spec) = &input.spec {
        if spec == "-" {
            stdin_consumed = true;
        }
        let text = crate::read_input(spec)?;
        if text.trim().is_empty() {
            return Err(usage_error(
                "the Query Spec input is empty; pass a document or a file path",
            ));
        }
        let dialect = cfg
            .effective
            .dialect
            .parse::<voyager_ogm::Dialect>()
            .map_err(|error| usage_error(error.to_string()).with_command(command))?;
        let parsed = crate::parse_spec_input(&text)?;
        let defer_falkordb_version = can_detect_version
            && matches!(engine, Some(EngineTarget::FalkorDb))
            && engine_version.is_none();
        let (compile_engine, compile_engine_version) = if defer_falkordb_version {
            (None, None)
        } else {
            (engine, engine_version)
        };
        let options = SpecCompileOptions::new()
            .with_graph_name(cfg.effective.graph_name.clone())
            .with_optimize(cfg.effective.optimize)
            .with_optimization_level(cfg.effective.optimization_level.clone())
            .with_use_cache(false)
            .with_engine(compile_engine)
            .with_engine_version(compile_engine_version.map(str::to_string));
        let result = voyager_ogm::spec::compile(&parsed.spec, dialect.canonical_name(), &options)
            .map_err(|error| {
            crate::print_warnings(error.warnings(), out);
            Failure::invalid_with_hint(&error, parsed.missing_version_and_envelope)
        })?;
        crate::print_warnings(&result.warnings, out);
        let compiled = result.compiled;
        let mut params = compiled
            .driver_params()
            .map_err(|error| net_failure(command, error))?;
        let user = read_user_params(input, &mut stdin_consumed)?;
        merge_user_params(command, &mut params, user)?;
        return Ok((
            ResolvedInput {
                statement: compiled.statement.clone(),
                params,
                compiled: Some(compiled),
            },
            Some(parsed),
        ));
    }
    if let Some(path) = &input.compiled {
        if path == "-" {
            stdin_consumed = true;
        }
        let text = crate::read_input(path)?;
        if text.trim().is_empty() {
            return Err(usage_error(
                "the compiled input is empty; pass the JSON from `voyager compile -f json` or a file path",
            ));
        }
        let compiled = parse_compiled_input(&text)?;
        for warning in &compiled.warnings {
            out.warn(warning);
        }
        let mut params = compiled
            .driver_params()
            .map_err(|error| net_failure(command, error))?;
        let user = read_user_params(input, &mut stdin_consumed)?;
        merge_user_params(command, &mut params, user)?;
        return Ok((
            ResolvedInput {
                statement: compiled.statement.clone(),
                params,
                compiled: Some(compiled),
            },
            None,
        ));
    }
    Err(usage_error(
        "no input; pass a query, --file, --spec, or --compiled",
    ))
}

fn needs_spec_engine_detection(
    connection: &ResolvedConnection,
    explicit_engine: Option<EngineTarget>,
    explicit_engine_version: Option<&str>,
    parsed_spec: Option<&crate::ParsedSpecInput>,
) -> bool {
    let detect_for_explicit_falkordb = matches!(
        (explicit_engine, explicit_engine_version),
        (Some(EngineTarget::FalkorDb), None)
    );
    (explicit_engine.is_none() || detect_for_explicit_falkordb)
        && parsed_spec.is_some()
        && matches!(
            connection.parsed.protocol,
            DatabaseProtocol::Bolt | DatabaseProtocol::Redis
        )
        && connection
            .cfg
            .effective
            .dialect
            .parse::<voyager_ogm::Dialect>()
            .is_ok_and(|dialect| {
                matches!(
                    dialect,
                    voyager_ogm::Dialect::Cypher
                        | voyager_ogm::Dialect::Cypher25
                        | voyager_ogm::Dialect::FalkorDb
                )
            })
}

fn recognized_bolt_product(info: &ServerInfo) -> Option<&'static str> {
    let product = info.product.as_deref()?.trim().to_ascii_lowercase();
    if product.is_empty() {
        return None;
    }
    if product.contains("neo4j") {
        return Some("neo4j");
    }
    if product.contains("memgraph") {
        return Some("memgraph");
    }
    if product.contains("falkor") {
        return Some("falkordb");
    }
    None
}

fn spec_needs_engine_guard(
    parsed: &crate::ParsedSpecInput,
    cfg: &voyager_ogm::config::ResolvedVoyagerConfig,
) -> bool {
    let Ok(dialect) = cfg.effective.dialect.parse::<voyager_ogm::Dialect>() else {
        return false;
    };
    if !dialect.is_cypher_family() {
        return false;
    }
    let base = SpecCompileOptions::new()
        .with_graph_name(cfg.effective.graph_name.clone())
        .with_optimize(cfg.effective.optimize)
        .with_optimization_level(cfg.effective.optimization_level.clone())
        .with_use_cache(false);
    if voyager_ogm::spec::compile(&parsed.spec, dialect.canonical_name(), &base).is_err() {
        return false;
    }
    [EngineTarget::Memgraph, EngineTarget::FalkorDb]
        .into_iter()
        .any(|engine| {
            let guarded = base.clone().with_engine(Some(engine));
            matches!(
                voyager_ogm::spec::compile(&parsed.spec, dialect.canonical_name(), &guarded),
                Err(error) if error.code() == voyager_ogm::ErrorCode::UnsupportedFeature
            )
        })
}

fn product_unknown_failure(command: &str, detail: Option<&str>) -> Failure {
    let message = match detail.map(str::trim).filter(|text| !text.is_empty()) {
        Some(detail) => format!(
            "cannot verify an engine-guarded query because the server product is unknown ({detail})"
        ),
        None => "cannot verify an engine-guarded query because the server product is unknown"
            .to_string(),
    };
    Failure::new(voyager_ogm::ErrorCode::UnsupportedFeature, message)
        .with_command(command)
        .with_context("layer", Value::String("compile".to_string()))
        .with_context("reason", Value::String("product_unknown".to_string()))
        .with_hint(
            "pass --engine explicitly (for example --engine neo4j_community, --engine memgraph, or --engine falkordb --engine-version 4.24.0), or check server_info() and retry",
        )
}

fn falkordb_version_from_info(
    connection: &ResolvedConnection,
    info: Option<&ServerInfo>,
) -> Option<String> {
    info.filter(|info| {
        engine_product(
            connection.parsed.protocol,
            connection_uses_age(connection),
            Some(info),
        ) == "falkordb"
    })
    .and_then(|info| info.module_version.clone())
}

#[derive(Copy, Clone)]
pub(crate) struct PostConnectServerInfo<'a> {
    pub(crate) info: Option<&'a ServerInfo>,
    pub(crate) error: Option<&'a str>,
}

impl<'a> PostConnectServerInfo<'a> {
    pub(crate) fn known(info: &'a ServerInfo) -> Self {
        Self {
            info: Some(info),
            error: None,
        }
    }
}

pub(crate) fn resolve_post_connect_spec_engine(
    command: &str,
    connection: &ResolvedConnection,
    parsed: &crate::ParsedSpecInput,
    explicit_engine: Option<EngineTarget>,
    explicit_engine_version: Option<&str>,
    server_info: PostConnectServerInfo<'_>,
) -> Result<Option<(EngineTarget, Option<String>)>, Failure> {
    let info = server_info.info;
    let info_error = server_info.error;
    if matches!(
        (explicit_engine, explicit_engine_version),
        (Some(EngineTarget::FalkorDb), None)
    ) {
        return Ok(Some((
            EngineTarget::FalkorDb,
            falkordb_version_from_info(connection, info),
        )));
    }
    if explicit_engine.is_some() {
        return Ok(None);
    }
    match connection.parsed.protocol {
        DatabaseProtocol::Redis => Ok(Some((
            EngineTarget::FalkorDb,
            info.and_then(|info| info.module_version.clone()),
        ))),
        DatabaseProtocol::Bolt => {
            if let Some(recognized) = info.and_then(recognized_bolt_product) {
                return Ok(match recognized {
                    "memgraph" => Some((EngineTarget::Memgraph, None)),
                    "falkordb" => Some((
                        EngineTarget::FalkorDb,
                        info.and_then(|info| info.module_version.clone()),
                    )),
                    _ => None,
                });
            }
            if explicit_falkordb_dialect(connection) {
                return Ok(Some((EngineTarget::FalkorDb, None)));
            }
            if spec_needs_engine_guard(parsed, &connection.cfg) {
                let detail = info_error
                    .map(str::trim)
                    .filter(|text| !text.is_empty())
                    .map(str::to_string)
                    .or_else(|| {
                        info.and_then(|info| info.product.as_deref())
                            .map(str::trim)
                            .filter(|product| !product.is_empty())
                            .map(|product| {
                                format!("server metadata reported unrecognised product '{product}'")
                            })
                    })
                    .unwrap_or_else(|| "server metadata did not report a product".to_string());
                return Err(product_unknown_failure(command, Some(&detail)));
            }
            Ok(None)
        }
        _ => Ok(None),
    }
}

fn validate_post_connect_spec(
    command: &str,
    connection: &ResolvedConnection,
    parsed: &crate::ParsedSpecInput,
    out: &OutputWriter,
    explicit_engine: Option<EngineTarget>,
    explicit_engine_version: Option<&str>,
    server_info: PostConnectServerInfo<'_>,
) -> Result<(), Failure> {
    if let Some((engine, engine_version)) = resolve_post_connect_spec_engine(
        command,
        connection,
        parsed,
        explicit_engine,
        explicit_engine_version,
        server_info,
    )? {
        validate_spec_for_detected_engine(
            parsed,
            &connection.cfg,
            out,
            engine,
            engine_version.as_deref(),
        )?;
    }
    Ok(())
}

fn validate_spec_for_detected_engine(
    parsed: &crate::ParsedSpecInput,
    cfg: &voyager_ogm::config::ResolvedVoyagerConfig,
    out: &OutputWriter,
    engine: EngineTarget,
    engine_version: Option<&str>,
) -> Result<(), Failure> {
    let dialect = cfg
        .effective
        .dialect
        .parse::<voyager_ogm::Dialect>()
        .map_err(|error| usage_error(error.to_string()))?;
    let options = SpecCompileOptions::new()
        .with_graph_name(cfg.effective.graph_name.clone())
        .with_optimize(cfg.effective.optimize)
        .with_optimization_level(cfg.effective.optimization_level.clone())
        .with_use_cache(false)
        .with_engine(Some(engine))
        .with_engine_version(engine_version.map(str::to_string));
    voyager_ogm::spec::compile(&parsed.spec, dialect.canonical_name(), &options)
        .map(|_| ())
        .map_err(|error| {
            crate::print_warnings(error.warnings(), out);
            Failure::invalid_with_hint(&error, parsed.missing_version_and_envelope)
        })?;
    Ok(())
}

fn read_user_params(
    input: &QueryInputArgs,
    stdin_consumed: &mut bool,
) -> Result<HashMap<String, ParamValue>, Failure> {
    let raw = if let Some(params) = &input.params {
        params.clone()
    } else if let Some(path) = &input.params_file {
        if path == "-" {
            if *stdin_consumed {
                return Err(usage_error(
                    "the query and --params-file cannot both read stdin",
                ));
            }
            *stdin_consumed = true;
        }
        crate::read_input(path)?
    } else {
        return Ok(HashMap::new());
    };
    let value: Value = serde_json::from_str(&raw)
        .map_err(|error| usage_error(format!("--params must be a JSON object: {error}")))?;
    let Value::Object(map) = value else {
        return Err(usage_error("--params must be a JSON object"));
    };
    Ok(map
        .into_iter()
        .map(|(name, value)| (name, ParamValue::Json(value)))
        .collect())
}

/// Merges caller parameters over the compiler's literal parameters.
///
/// A caller key in the reserved `$__v<n>` namespace (ASCII case-insensitive) is
/// refused because it names a compiler-generated literal parameter, even when
/// the compiled document does not currently use that name.
fn merge_user_params(
    command: &str,
    params: &mut HashMap<String, ParamValue>,
    user: HashMap<String, ParamValue>,
) -> Result<(), Failure> {
    for (name, value) in user {
        if voyager_ogm::emitters::is_reserved_param_name(&name) {
            return Err(Failure::new(
                voyager_ogm::ErrorCode::InvalidInput,
                format!(
                    "parameter {name:?} is reserved for compiler-generated literal parameters; rename the --params key"
                ),
            )
            .with_command(command)
            .with_context("parameter", Value::String(name)));
        }
        params.insert(name, value);
    }
    Ok(())
}

fn parse_compiled_input(text: &str) -> Result<CompiledQuery, Failure> {
    let value: Value = serde_json::from_str(text).map_err(|error| {
        input_document_error(format!("--compiled input is not valid JSON: {error}"))
    })?;
    if !value.is_object() || value.get("statement").is_none() {
        return Err(input_document_error(
            "--compiled expects the JSON object produced by `voyager compile -f json` for one dialect",
        ));
    }
    if let Ok(compiled) = serde_json::from_value::<CompiledQuery>(value.clone()) {
        return Ok(compiled);
    }
    let payload: CompiledPayload = serde_json::from_value(value)
        .map_err(|error| input_document_error(format!("--compiled JSON is invalid: {error}")))?;
    let parameters = payload
        .parameters
        .into_iter()
        .map(|(name, value)| (name, json_to_literal(&value)))
        .collect();
    let mut compiled = CompiledQuery::new(payload.statement, parameters)
        .with_warnings(payload.warnings)
        .with_mutation_info(
            payload.contains_mutation,
            payload.contains_destructive_mutation,
            payload.mutation_clause,
            payload.destructive_clause,
        );
    compiled.execution_mode = ExecutionMode::Normal;
    Ok(compiled)
}

#[derive(Deserialize)]
struct CompiledPayload {
    statement: String,
    #[serde(default)]
    parameters: Map<String, Value>,
    #[serde(default)]
    warnings: Vec<String>,
    #[serde(default)]
    contains_mutation: Option<bool>,
    #[serde(default)]
    contains_destructive_mutation: Option<bool>,
    #[serde(default)]
    mutation_clause: Option<String>,
    #[serde(default)]
    destructive_clause: Option<String>,
}

pub(crate) fn json_to_literal(value: &Value) -> LiteralValue {
    if let Some(float) = json_float_sentinel(value) {
        return LiteralValue::Float64(float);
    }
    match value {
        Value::Null => LiteralValue::Null,
        Value::Bool(value) => LiteralValue::Bool(*value),
        Value::Number(number) => number
            .as_i64()
            .map(LiteralValue::Int64)
            .or_else(|| number.as_f64().map(LiteralValue::Float64))
            .unwrap_or(LiteralValue::Null),
        Value::String(value) => LiteralValue::String(value.clone()),
        Value::Array(values) => LiteralValue::List(values.iter().map(json_to_literal).collect()),
        Value::Object(map) => LiteralValue::Map(
            map.iter()
                .map(|(key, value)| (key.clone(), json_to_literal(value)))
                .collect(),
        ),
    }
}

/// Recognizes the Query Spec non-finite float sentinel (`{"$voyager_float": "NaN"}`)
/// at any nesting depth in a compiled document's parameter map.
fn json_float_sentinel(value: &Value) -> Option<f64> {
    let Value::Object(members) = value else {
        return None;
    };
    if members.len() != 1 {
        return None;
    }
    let token = members.get("$voyager_float")?.as_str()?;
    match token {
        "NaN" => Some(f64::NAN),
        "Infinity" => Some(f64::INFINITY),
        "-Infinity" => Some(f64::NEG_INFINITY),
        _ => None,
    }
}

struct DriverParamSafety<'a>(&'a HashMap<String, ParamValue>);

fn json_value_param_safety(value: &Value) -> BoundParamSafety {
    match value {
        Value::Null => BoundParamSafety::NullableOrUnknown,
        Value::Array(items) => {
            if items.iter().all(|item| {
                !matches!(
                    json_value_param_safety(item),
                    BoundParamSafety::NullableOrUnknown
                )
            }) {
                BoundParamSafety::NonNullScalarOrList
            } else {
                BoundParamSafety::NullableOrUnknown
            }
        }
        Value::Object(entries) => {
            if entries.values().all(|val| {
                !matches!(
                    json_value_param_safety(val),
                    BoundParamSafety::NullableOrUnknown
                )
            }) {
                BoundParamSafety::NonNullMap
            } else {
                BoundParamSafety::NullableOrUnknown
            }
        }
        _ => BoundParamSafety::NonNullScalarOrList,
    }
}

fn param_value_safety(value: &ParamValue) -> BoundParamSafety {
    match value {
        ParamValue::Json(v) => json_value_param_safety(v),
        ParamValue::Jsonb(inner) => param_value_safety(inner),
        ParamValue::List(items) => {
            if items.iter().all(|item| {
                !matches!(
                    param_value_safety(item),
                    BoundParamSafety::NullableOrUnknown
                )
            }) {
                BoundParamSafety::NonNullScalarOrList
            } else {
                BoundParamSafety::NullableOrUnknown
            }
        }
        ParamValue::Map(entries) => {
            if entries
                .values()
                .all(|val| !matches!(param_value_safety(val), BoundParamSafety::NullableOrUnknown))
            {
                BoundParamSafety::NonNullMap
            } else {
                BoundParamSafety::NullableOrUnknown
            }
        }
        _ => BoundParamSafety::NonNullScalarOrList,
    }
}

impl ParamSafetyLookup for DriverParamSafety<'_> {
    fn lookup(&self, name: &str) -> BoundParamSafety {
        self.0
            .get(name)
            .map_or(BoundParamSafety::NullableOrUnknown, param_value_safety)
    }
}

fn enforce_exec_governance(
    connection: &ResolvedConnection,
    input: &ResolvedInput,
) -> Result<(), Failure> {
    let target = governance_target(connection);
    let server_enforced = read_only_server_enforced(connection, target);
    enforce_exec_governance_with_target(connection, input, target, server_enforced)
}

fn enforce_exec_governance_with_target(
    connection: &ResolvedConnection,
    input: &ResolvedInput,
    target: GovernanceTarget,
    read_only_server_enforced: bool,
) -> Result<(), Failure> {
    if let Some(compiled) = input.compiled.as_ref() {
        return enforce_compiled_governance_with_params(
            connection,
            "exec",
            compiled,
            &input.params,
            target,
            read_only_server_enforced,
        );
    }
    enforce_raw_governance_with(
        connection,
        "exec",
        &input.statement,
        target,
        read_only_server_enforced,
    )
}

pub(crate) fn governance_target_with_engine(
    connection: &ResolvedConnection,
    server_product: Option<&str>,
    standard_conforming_strings: bool,
) -> GovernanceTarget {
    match connection.parsed.protocol {
        DatabaseProtocol::Postgres => {
            if connection_uses_age(connection) {
                GovernanceTarget::Age {
                    standard_conforming_strings,
                }
            } else {
                GovernanceTarget::PostgresPgq {
                    standard_conforming_strings,
                }
            }
        }
        DatabaseProtocol::DuckDb => GovernanceTarget::DuckPgq,
        DatabaseProtocol::Redis => GovernanceTarget::CypherFalkorDb,
        DatabaseProtocol::Bolt => {
            // The handshake product decides the guardrail target when it names
            // a known product, overriding a contradicting explicit dialect.
            let product = server_product.map(str::to_ascii_lowercase);
            if product.as_deref().is_some_and(|p| p.contains("falkor")) {
                return GovernanceTarget::CypherFalkorDb;
            }
            if product.as_deref().is_some_and(|p| p.contains("memgraph")) {
                return GovernanceTarget::CypherMemgraph;
            }
            if product.as_deref().is_some_and(|p| p.contains("neo4j")) {
                return GovernanceTarget::CypherNeo4j;
            }
            let dialect = connection.cfg.effective.dialect.trim().to_ascii_lowercase();
            match dialect.as_str() {
                "iso_gql" | "gql" => GovernanceTarget::IsoGql,
                "memgraph" => GovernanceTarget::CypherMemgraph,
                "falkordb" | "falkor" => GovernanceTarget::CypherFalkorDb,
                _ => GovernanceTarget::CypherBoltAmbiguous,
            }
        }
        _ => GovernanceTarget::Unknown,
    }
}

pub(crate) fn governance_target(connection: &ResolvedConnection) -> GovernanceTarget {
    governance_target_with_engine(connection, None, true)
}

pub(crate) fn read_only_server_enforced(
    connection: &ResolvedConnection,
    target: GovernanceTarget,
) -> bool {
    match connection.parsed.protocol {
        DatabaseProtocol::Postgres => true,
        DatabaseProtocol::DuckDb => false,
        DatabaseProtocol::Redis => true,
        DatabaseProtocol::Bolt => match target {
            GovernanceTarget::CypherFalkorDb => false,
            GovernanceTarget::CypherNeo4j | GovernanceTarget::CypherMemgraph => true,
            // Pre-connect generic Bolt keeps server-enforced semantics until the
            // handshake identifies a product that does not enforce read mode.
            GovernanceTarget::CypherBoltAmbiguous => true,
            _ => true,
        },
        _ => true,
    }
}

/// Applies the protected and read-only guardrails to a raw statement before it
/// is sent to an engine.
#[cfg(test)]
pub(crate) fn enforce_raw_governance(
    connection: &ResolvedConnection,
    command: &str,
    statement: &str,
) -> Result<(), Failure> {
    let target = governance_target(connection);
    let server_enforced = read_only_server_enforced(connection, target);
    enforce_raw_governance_with(connection, command, statement, target, server_enforced)
}

pub(crate) fn enforce_raw_governance_with(
    connection: &ResolvedConnection,
    command: &str,
    statement: &str,
    target: GovernanceTarget,
    read_only_server_enforced: bool,
) -> Result<(), Failure> {
    let verdict = classify_statement(statement, target);
    if connection.read_only {
        let mut ro_verdict = verdict.clone();
        if target != GovernanceTarget::DuckPgq {
            let dual = classify_statement(statement, GovernanceTarget::Unknown);
            ro_verdict.merge_flag_only_verdict(&dual);
        }
        if ro_verdict.contains_mutation {
            let clause = ro_verdict
                .destructive_clause
                .or(ro_verdict.mutation_clause)
                .or(verdict.destructive_clause)
                .or(verdict.mutation_clause)
                .unwrap_or("mutation");
            let message =
                format!("cannot execute mutating query ({clause}) on a read-only profile");
            return Err(
                Failure::new(voyager_ogm::ErrorCode::ReadOnlyViolation, message)
                    .with_command(command)
                    .with_context("clause", Value::String(clause.to_string())),
            );
        }
        if let Err(refusal) = evaluate_policy(
            &ro_verdict,
            Strictness::ReadOnly {
                server_enforced: read_only_server_enforced,
            },
        ) {
            let clause = refusal
                .clause
                .or(ro_verdict.destructive_clause)
                .or(ro_verdict.mutation_clause)
                .or(ro_verdict.read_only_disallowed)
                .unwrap_or("mutation");
            let message = if refusal.code == voyager_ogm::ErrorCode::UnsupportedFeature {
                match ro_verdict.copy_streaming {
                    Some(CopyStreamingKind::FromStdin) => "COPY ... FROM STDIN streaming is not supported by the PostgreSQL driver; use SELECT or parameterized queries instead".to_string(),
                    Some(CopyStreamingKind::ToStdout) => "COPY ... TO STDOUT streaming is not supported by the PostgreSQL driver; use SELECT to query rows instead".to_string(),
                    None | Some(_) => format!("statement ({clause}) is refused on a read-only profile"),
                }
            } else if refusal.code == voyager_ogm::ErrorCode::ReadOnlyViolation {
                format!("cannot execute mutating query ({clause}) on a read-only profile")
            } else {
                format!("statement ({clause}) is refused on a read-only profile")
            };
            return Err(Failure::new(refusal.code, message)
                .with_command(command)
                .with_context("clause", Value::String(clause.to_string())));
        }
    }
    if !connection.cfg.effective.protected || connection.cfg.effective.allow_destructive {
        return Ok(());
    }
    if let Err(refusal) = evaluate_policy(&verdict, Strictness::ProtectedRaw) {
        let clause = refusal
            .clause
            .or(verdict.destructive_clause)
            .or(verdict.mutation_clause)
            .or(verdict.read_only_disallowed)
            .unwrap_or("raw statement");
        let message = format!("destructive clause ({clause}) is blocked on a protected profile");
        return Err(Failure::new(refusal.code, message)
            .with_command(command)
            .with_context("clause", Value::String(clause.to_string())));
    }
    Ok(())
}

fn compiled_metadata_for(compiled: &CompiledQuery) -> CompiledMetadata<'_> {
    CompiledMetadata::new()
        .with_contains_mutation(compiled.contains_mutation)
        .with_contains_destructive_mutation(compiled.contains_destructive_mutation)
        .with_mutation_clause(compiled.mutation_clause.as_deref())
        .with_destructive_clause(compiled.destructive_clause.as_deref())
}

fn classify_compiled_for_exec(
    compiled: &CompiledQuery,
    params: &HashMap<String, ParamValue>,
    target: GovernanceTarget,
) -> StatementVerdict {
    let lookup = DriverParamSafety(params);
    classify_compiled(
        &compiled.statement,
        target,
        &lookup,
        compiled_metadata_for(compiled),
    )
}

fn check_compiled_read_only(
    command: &str,
    compiled: &CompiledQuery,
    params: &HashMap<String, ParamValue>,
    target: GovernanceTarget,
    verdict: &StatementVerdict,
    require_known_mutation: bool,
    analyze: bool,
) -> Result<(), Failure> {
    let mut ro_verdict = verdict.clone();
    if target != GovernanceTarget::DuckPgq {
        let dual = classify_compiled_for_exec(compiled, params, GovernanceTarget::Unknown);
        ro_verdict.merge_flag_only_verdict(&dual);
    }
    let blocked_by_policy = evaluate_policy(
        &ro_verdict,
        Strictness::ReadOnly {
            server_enforced: false,
        },
    )
    .err();
    let blocked_by_flags = ro_verdict.contains_mutation
        || (require_known_mutation && ro_verdict.metadata_unknown_mutation)
        || ro_verdict.class != StatementClass::Read;
    if blocked_by_policy.is_none() && !blocked_by_flags {
        return Ok(());
    }
    let (code, clause) = if let Some(refusal) = blocked_by_policy {
        (
            refusal.code,
            refusal
                .clause
                .or(ro_verdict.destructive_clause)
                .or(ro_verdict.mutation_clause)
                .or(ro_verdict.read_only_disallowed)
                .or(compiled.mutation_clause.as_deref())
                .unwrap_or("mutation"),
        )
    } else {
        (
            voyager_ogm::ErrorCode::ReadOnlyViolation,
            ro_verdict
                .destructive_clause
                .or(ro_verdict.mutation_clause)
                .or(compiled.mutation_clause.as_deref())
                .unwrap_or("mutation"),
        )
    };
    let message = if code == voyager_ogm::ErrorCode::UnsupportedFeature {
        match ro_verdict.copy_streaming {
            Some(CopyStreamingKind::FromStdin) => "COPY ... FROM STDIN streaming is not supported by the PostgreSQL driver; use SELECT or parameterized queries instead".to_string(),
            Some(CopyStreamingKind::ToStdout) => "COPY ... TO STDOUT streaming is not supported by the PostgreSQL driver; use SELECT to query rows instead".to_string(),
            None | Some(_) => format!("statement ({clause}) is refused on a read-only profile"),
        }
    } else if analyze {
        format!(
            "--analyze executes the statement; mutating query ({clause}) is refused on a read-only profile"
        )
    } else {
        format!("cannot execute mutating query ({clause}) on a read-only profile")
    };
    Err(Failure::new(code, message)
        .with_command(command)
        .with_context("clause", Value::String(clause.to_string())))
}

#[cfg(test)]
pub(crate) fn enforce_compiled_governance(
    connection: &ResolvedConnection,
    command: &str,
    compiled: Option<&CompiledQuery>,
) -> Result<(), Failure> {
    let Some(compiled) = compiled else {
        return Ok(());
    };
    let params = compiled.driver_params().unwrap_or_default();
    let target = governance_target(connection);
    let server_enforced = read_only_server_enforced(connection, target);
    enforce_compiled_governance_with_params(
        connection,
        command,
        compiled,
        &params,
        target,
        server_enforced,
    )
}

pub(crate) fn enforce_compiled_governance_with_params(
    connection: &ResolvedConnection,
    command: &str,
    compiled: &CompiledQuery,
    params: &HashMap<String, ParamValue>,
    target: GovernanceTarget,
    read_only_server_enforced: bool,
) -> Result<(), Failure> {
    let verdict = classify_compiled_for_exec(compiled, params, target);
    if connection.read_only {
        check_compiled_read_only(
            command,
            compiled,
            params,
            target,
            &verdict,
            !read_only_server_enforced,
            false,
        )?;
    }
    if connection.cfg.effective.protected
        && !connection.cfg.effective.allow_destructive
        && let Err(refusal) = evaluate_policy(
            &verdict,
            Strictness::ProtectedCompiled {
                require_known_metadata: true,
            },
        )
    {
        let clause = refusal
            .clause
            .or(compiled.destructive_clause.as_deref())
            .or(verdict.destructive_clause)
            .or(verdict.mutation_clause)
            .unwrap_or("destructive clause");
        let message = format!("destructive clause ({clause}) is blocked on a protected profile");
        return Err(Failure::new(refusal.code, message)
            .with_command(command)
            .with_context("clause", Value::String(clause.to_string())));
    }
    Ok(())
}

pub(crate) fn enforce_analyze_governance(
    connection: &ResolvedConnection,
    command: &str,
    input: &ResolvedInput,
    analyze: bool,
) -> Result<(), Failure> {
    let target = governance_target(connection);
    let server_enforced = read_only_server_enforced(connection, target);
    enforce_analyze_governance_with(connection, command, input, analyze, target, server_enforced)
}

pub(crate) fn enforce_analyze_governance_with(
    connection: &ResolvedConnection,
    command: &str,
    input: &ResolvedInput,
    analyze: bool,
    target: GovernanceTarget,
    read_only_server_enforced: bool,
) -> Result<(), Failure> {
    if !analyze {
        return Ok(());
    }
    let allow_destructive = connection.cfg.effective.allow_destructive;
    let protected = connection.cfg.effective.protected;

    if input.compiled.is_none() {
        // A raw statement cannot be proven non-mutating: the lexical classifier skips
        // string and dollar-quoted bodies, and a SELECT wrapper can still execute a
        // write. Fail closed on protected profiles and on engines whose PROFILE path
        // has no read-only server-side mode.
        let classification = classify_statement(&input.statement, target);
        if protected && !allow_destructive {
            let clause = classification
                .destructive_clause
                .or(classification.mutation_clause)
                .unwrap_or("raw statement");
            let message = "--analyze executes a raw statement that cannot be proven non-mutating; destructive clauses are blocked on a protected profile (use --compiled for verified input or --allow-destructive)";
            return Err(
                Failure::new(voyager_ogm::ErrorCode::DestructiveOperationBlocked, message)
                    .with_command(command)
                    .with_context("clause", Value::String(clause.to_string())),
            );
        }
        if connection.read_only && connection.parsed.protocol == DatabaseProtocol::Redis {
            let message = "--analyze uses FalkorDB GRAPH.PROFILE, which executes the statement and has no read-only server-side mode; pass --compiled with non-mutating metadata instead";
            return Err(
                Failure::new(voyager_ogm::ErrorCode::ReadOnlyViolation, message)
                    .with_command(command)
                    .with_context("clause", Value::String("GRAPH.PROFILE".to_string())),
            );
        }
        if connection.read_only {
            let mut ro_verdict = classification.clone();
            if target != GovernanceTarget::DuckPgq {
                let dual = classify_statement(&input.statement, GovernanceTarget::Unknown);
                ro_verdict.merge_flag_only_verdict(&dual);
            }
            if ro_verdict.contains_mutation {
                let clause = ro_verdict
                    .destructive_clause
                    .or(ro_verdict.mutation_clause)
                    .or(classification.destructive_clause)
                    .or(classification.mutation_clause)
                    .unwrap_or("mutation");
                let message = format!(
                    "--analyze executes the statement; mutating query ({clause}) is refused on a read-only profile"
                );
                return Err(
                    Failure::new(voyager_ogm::ErrorCode::ReadOnlyViolation, message)
                        .with_command(command)
                        .with_context("clause", Value::String(clause.to_string())),
                );
            }
            if let Err(refusal) = evaluate_policy(
                &ro_verdict,
                Strictness::ReadOnly {
                    server_enforced: read_only_server_enforced,
                },
            ) {
                let clause = refusal
                    .clause
                    .or(ro_verdict.destructive_clause)
                    .or(ro_verdict.mutation_clause)
                    .or(ro_verdict.read_only_disallowed)
                    .unwrap_or("mutation");
                let message = format!(
                    "--analyze executes the statement; mutating query ({clause}) is refused on a read-only profile"
                );
                return Err(Failure::new(refusal.code, message)
                    .with_command(command)
                    .with_context("clause", Value::String(clause.to_string())));
            }
        }
        return Ok(());
    }

    let compiled = input.compiled.as_ref().expect("compiled input present");
    let verdict = classify_compiled_for_exec(compiled, &input.params, target);
    if connection.read_only {
        check_compiled_read_only(
            command,
            compiled,
            &input.params,
            target,
            &verdict,
            true,
            true,
        )?;
    }
    if protected
        && !allow_destructive
        && let Err(refusal) = evaluate_policy(
            &verdict,
            Strictness::ProtectedCompiled {
                require_known_metadata: true,
            },
        )
    {
        let clause = refusal
            .clause
            .or(compiled.destructive_clause.as_deref())
            .or(verdict.destructive_clause)
            .or(verdict.mutation_clause)
            .unwrap_or("destructive clause");
        let message = format!(
            "--analyze executes the statement; destructive clause ({clause}) is blocked on a protected profile"
        );
        return Err(Failure::new(refusal.code, message)
            .with_command(command)
            .with_context("clause", Value::String(clause.to_string())));
    }
    Ok(())
}

/// Detected engine and wire protocol written into `exec` JSON documents.
#[derive(Clone, Copy, Debug)]
struct ExecutionMeta<'a> {
    engine: &'a str,
    protocol: &'a str,
}

#[cfg(test)]
async fn write_rows(
    stream: &mut ResultStream<Box<dyn AsyncConnection>>,
    format: QueryFormat,
    cap: Option<u64>,
    statement: &str,
    out: &OutputWriter,
    sink: &mut RowSink,
) -> Result<(), Failure> {
    let meta = ExecutionMeta {
        engine: "neo4j",
        protocol: "bolt",
    };
    write_rows_with_meta(stream, format, cap, statement, out, sink, &meta).await
}

async fn write_rows_with_meta(
    stream: &mut ResultStream<Box<dyn AsyncConnection>>,
    format: QueryFormat,
    cap: Option<u64>,
    statement: &str,
    out: &OutputWriter,
    sink: &mut RowSink,
    meta: &ExecutionMeta<'_>,
) -> Result<(), Failure> {
    let columns = stream.columns().to_vec();
    let column_hints = stream.column_hints().to_vec();
    let (json_columns, renamed_columns) = disambiguate_columns(&columns);
    if renamed_columns {
        out.warn("duplicate column names were disambiguated with numeric suffixes in JSON output");
    }
    let max_rows = cap.and_then(|cap| usize::try_from(cap).ok());
    let mut row_count = 0usize;
    let mut truncated = false;
    let mut buffered = Vec::new();
    let mut json_types = (format == QueryFormat::Json)
        .then(|| ColumnTypeTracker::new(json_columns.len(), &column_hints));

    match format {
        QueryFormat::Json => {
            let columns_json = serde_json::to_string(&json_columns).unwrap_or_else(|_| "[]".into());
            write_sink(
                sink,
                &format!(
                    "{{\"engine\":{},\"protocol\":{},\"columns\":{columns_json},\"rows\":[",
                    serde_json::to_string(meta.engine).unwrap_or_else(|_| "null".into()),
                    serde_json::to_string(meta.protocol).unwrap_or_else(|_| "null".into()),
                ),
            )?;
        }
        QueryFormat::Csv => {
            let mut header = String::new();
            for (index, column) in columns.iter().enumerate() {
                if index > 0 {
                    header.push(',');
                }
                header.push_str(&csv_field(&neutralise_csv_formula(column)));
            }
            header.push('\n');
            write_sink(sink, &header)?;
        }
        QueryFormat::Jsonl | QueryFormat::Table => {}
    }

    let mut first_json_row = true;
    loop {
        if max_rows.is_some_and(|max| row_count >= max) {
            break;
        }
        let chunk = match stream.next_chunk().await {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(error) => {
                let failure = net_failure_with_statement("exec", error, statement);
                if let Some(types) = &json_types {
                    close_json_after_error(sink, format, row_count, out, types);
                }
                return Err(failure);
            }
        };
        if chunk.rows.is_empty() {
            continue;
        }
        let chunk_len = chunk.rows.len();
        for (index, row) in chunk.rows.into_iter().enumerate() {
            if max_rows.is_some_and(|max| row_count >= max) {
                truncated = true;
                break;
            }
            match format {
                QueryFormat::Json => {
                    if !first_json_row {
                        write_sink(sink, ",")?;
                    }
                    first_json_row = false;
                    if let Some(types) = json_types.as_mut() {
                        types.observe_row(&row);
                    }
                    let object = row_object(&json_columns, &row);
                    write_sink(
                        sink,
                        &serde_json::to_string(&object).unwrap_or_else(|_| "{}".into()),
                    )?;
                }
                QueryFormat::Jsonl => {
                    let object = row_object(&json_columns, &row);
                    write_sink(
                        sink,
                        &format!(
                            "{}\n",
                            serde_json::to_string(&object).unwrap_or_else(|_| "{}".into())
                        ),
                    )?;
                }
                QueryFormat::Csv => {
                    let mut line = String::new();
                    for (cell_index, value) in row.iter().enumerate() {
                        if cell_index > 0 {
                            line.push(',');
                        }
                        line.push_str(&csv_field(&csv_cell(value)));
                    }
                    line.push('\n');
                    write_sink(sink, &line)?;
                }
                QueryFormat::Table => {
                    buffered.push(
                        row.iter()
                            .map(|value| cell_text(value, "NULL"))
                            .collect::<Vec<_>>(),
                    );
                }
            }
            row_count += 1;
            if index + 1 < chunk_len && max_rows.is_some_and(|max| row_count >= max) {
                truncated = true;
            }
        }
        sink.flush().map_err(|error| sink_error(sink, error))?;
    }

    // Only report truncation when a row was actually dropped: peek past the cap
    // instead of guessing from the wire state.
    if !truncated && max_rows.is_some_and(|max| row_count >= max) {
        loop {
            match stream.next_chunk().await {
                Ok(Some(chunk)) if chunk.rows.is_empty() => continue,
                Ok(Some(_)) => {
                    truncated = true;
                    break;
                }
                Ok(None) => break,
                Err(error) => {
                    let failure = net_failure_with_statement("exec", error, statement);
                    if let Some(types) = &json_types {
                        close_json_after_error(sink, format, row_count, out, types);
                    }
                    return Err(failure);
                }
            }
        }
    }

    match format {
        QueryFormat::Json => {
            let types_json = json_types
                .as_ref()
                .map(json_column_types_json)
                .unwrap_or_else(|| "[]".into());
            write_sink(
                sink,
                &format!(
                    "],\"row_count\":{row_count},\"truncated\":{truncated},\"warnings\":{},\"column_types\":{types_json}}}\n",
                    crate::render_json(&Value::Array(out.warning_values()))
                ),
            )?;
        }
        QueryFormat::Csv | QueryFormat::Jsonl if truncated => {
            out.warn_coded(
                "ROW_LIMIT_REACHED",
                &format!(
                    "output truncated at {row_count} rows; use --limit 0 or --all to read every row"
                ),
            );
        }
        QueryFormat::Table => {
            if truncated {
                out.warn_coded(
                    "ROW_LIMIT_REACHED",
                    &format!(
                        "output truncated at {row_count} rows; use --limit 0 or --all to read every row"
                    ),
                );
            }
            let headers = columns.iter().map(String::as_str).collect::<Vec<_>>();
            let rendered = if sink.is_stdout() {
                out.render_table_fitted(&headers, &buffered, EXEC_TABLE_HINT)
            } else {
                out.render_table_plain(&headers, &buffered)
            };
            write_sink(sink, &rendered)?;
        }
        _ => {}
    }
    sink.flush().map_err(|error| sink_error(sink, error))?;
    sink.commit().map_err(|error| sink_error(sink, error))?;
    Ok(())
}

fn json_column_types_json(tracker: &ColumnTypeTracker) -> String {
    serde_json::to_string(&tracker.labels()).unwrap_or_else(|_| "[]".into())
}

/// Rows rendered in memory with the same encoders and row-cap rules as `exec`.
#[cfg(feature = "shell")]
pub(crate) struct BufferedRows {
    pub(crate) text: String,
}

/// Renders buffered result rows for the interactive shell.
///
/// This shares column disambiguation, cell encoding, table rendering, and the
/// `ROW_LIMIT_REACHED` warning with the streaming `exec` writer.
#[cfg(feature = "shell")]
pub(crate) fn render_buffered_rows(
    columns: &[String],
    rows: &[Vec<voyager_drivers::ResultValue>],
    format: QueryFormat,
    cap: Option<u64>,
    out: &OutputWriter,
) -> BufferedRows {
    let (json_columns, renamed_columns) = disambiguate_columns(columns);
    if renamed_columns {
        out.warn("duplicate column names were disambiguated with numeric suffixes in JSON output");
    }
    let max_rows = cap.and_then(|cap| usize::try_from(cap).ok());
    let truncated = max_rows.is_some_and(|max| rows.len() > max);
    let emitted = match max_rows {
        Some(max) => rows.iter().take(max).collect::<Vec<_>>(),
        None => rows.iter().collect::<Vec<_>>(),
    };
    let row_count = emitted.len();
    let mut text = String::new();
    match format {
        QueryFormat::Json => {
            let columns_json = serde_json::to_string(&json_columns).unwrap_or_else(|_| "[]".into());
            text.push_str(&format!("{{\"columns\":{columns_json},\"rows\":["));
            for (index, row) in emitted.iter().enumerate() {
                if index > 0 {
                    text.push(',');
                }
                let object = row_object(&json_columns, row);
                text.push_str(&serde_json::to_string(&object).unwrap_or_else(|_| "{}".into()));
            }
            text.push_str(&format!(
                "],\"row_count\":{row_count},\"truncated\":{truncated},\"warnings\":{}}}\n",
                crate::render_json(&Value::Array(out.warning_values()))
            ));
        }
        QueryFormat::Jsonl => {
            for row in &emitted {
                let object = row_object(&json_columns, row);
                text.push_str(&serde_json::to_string(&object).unwrap_or_else(|_| "{}".into()));
                text.push('\n');
            }
        }
        QueryFormat::Csv => {
            for (index, column) in columns.iter().enumerate() {
                if index > 0 {
                    text.push(',');
                }
                text.push_str(&csv_field(&neutralise_csv_formula(column)));
            }
            text.push('\n');
            for row in &emitted {
                for (index, value) in row.iter().enumerate() {
                    if index > 0 {
                        text.push(',');
                    }
                    text.push_str(&csv_field(&csv_cell(value)));
                }
                text.push('\n');
            }
        }
        QueryFormat::Table => {
            let headers = columns.iter().map(String::as_str).collect::<Vec<_>>();
            let buffered = emitted
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|value| cell_text(value, "NULL"))
                        .collect::<Vec<_>>()
                })
                .collect::<Vec<_>>();
            text.push_str(&out.render_table(&headers, &buffered));
        }
    }
    if truncated && format != QueryFormat::Json {
        out.warn_coded(
            "ROW_LIMIT_REACHED",
            &format!("output truncated at {row_count} rows; use :limit 0 to read every row"),
        );
    }
    BufferedRows { text }
}

fn close_json_after_error(
    sink: &mut RowSink,
    format: QueryFormat,
    row_count: usize,
    out: &OutputWriter,
    column_types: &ColumnTypeTracker,
) {
    if format != QueryFormat::Json || !sink.is_stdout() {
        return;
    }
    // Standard output cannot be rolled back: close the rows array and mark the
    // document aborted. The single error object is written to stderr by the
    // command's failure path, never duplicated on stdout.
    let suffix = format!(
        "],\"row_count\":{row_count},\"truncated\":true,\"aborted\":true,\"warnings\":{},\"column_types\":{}}}\n",
        crate::render_json(&Value::Array(out.warning_values())),
        json_column_types_json(column_types),
    );
    let _ = sink.write_all(suffix.as_bytes());
    let _ = sink.flush();
}

fn disambiguate_columns(columns: &[String]) -> (Vec<String>, bool) {
    let mut used = std::collections::HashSet::new();
    let mut renamed = false;
    let mut output = Vec::with_capacity(columns.len());
    for column in columns {
        if used.insert(column.clone()) {
            output.push(column.clone());
            continue;
        }
        renamed = true;
        let mut suffix = 2usize;
        loop {
            let candidate = format!("{column}_{suffix}");
            if used.insert(candidate.clone()) {
                output.push(candidate);
                break;
            }
            suffix += 1;
        }
    }
    (output, renamed)
}

fn sink_error(sink: &RowSink, error: io::Error) -> Failure {
    io_failure(sink.command(), sink.path(), error)
}

/// Returns the Query Spec tag spelling for a non-finite float.
fn non_finite_token(number: f64) -> Option<&'static str> {
    if number.is_nan() {
        Some("NaN")
    } else if number.is_infinite() {
        Some(if number.is_sign_positive() {
            "Infinity"
        } else {
            "-Infinity"
        })
    } else {
        None
    }
}

/// Converts a result value to output JSON, tagging non-finite floats with the
/// Query Spec sentinel (`{"$voyager_float": "NaN"}`) at every nesting depth.
pub(crate) fn output_json(value: &voyager_drivers::ResultValue) -> Value {
    use voyager_drivers::ResultValue as V;
    match value {
        V::Float(number) => match non_finite_token(*number) {
            Some(token) => json!({"$voyager_float": token}),
            None => value.to_canonical_json(),
        },
        V::Date(days) => Value::String(format_cli_date_days(*days)),
        V::LocalDateTime {
            seconds,
            nanoseconds,
        } => Value::String(format_cli_local_datetime(*seconds, *nanoseconds)),
        V::DateTime(datetime) => Value::String(fix_iso_year(&datetime.to_iso_string())),
        V::List(items) => Value::Array(items.iter().map(output_json).collect()),
        V::Map(map) => {
            let mut object = Map::with_capacity(map.len());
            for (key, item) in map.iter() {
                object.insert(key.to_string(), output_json(item));
            }
            Value::Object(object)
        }
        V::Node(node) => output_node_json(node),
        V::Relationship(relationship) => output_relationship_json(relationship),
        V::Path(path) => {
            let mut object = Map::with_capacity(3);
            object.insert("kind".to_string(), Value::String("path".to_string()));
            object.insert(
                "nodes".to_string(),
                Value::Array(path.nodes.iter().map(output_node_json).collect()),
            );
            object.insert(
                "relationships".to_string(),
                Value::Array(
                    path.relationships
                        .iter()
                        .map(output_relationship_json)
                        .collect(),
                ),
            );
            Value::Object(object)
        }
        V::Structure(structure) => json!({
            "tag": structure.tag,
            "fields": structure
                .fields
                .iter()
                .map(output_json)
                .collect::<Vec<_>>(),
        }),
        _ => value.to_canonical_json(),
    }
}

fn output_node_json(node: &voyager_drivers::value::ResultNode) -> Value {
    let mut labels: Vec<&str> = node.labels.iter().map(AsRef::as_ref).collect();
    labels.sort_unstable();
    let mut properties = Map::with_capacity(node.properties.len());
    for (key, value) in node.properties.iter() {
        properties.insert(key.to_string(), output_json(value));
    }
    json!({
        "kind": "node",
        "id": node.id,
        "element_id": node.element_id.as_deref(),
        "labels": labels,
        "properties": Value::Object(properties),
    })
}

fn output_relationship_json(relationship: &voyager_drivers::value::ResultRelationship) -> Value {
    let mut properties = Map::with_capacity(relationship.properties.len());
    for (key, value) in relationship.properties.iter() {
        properties.insert(key.to_string(), output_json(value));
    }
    let mut object = Map::with_capacity(9);
    object.insert(
        "kind".to_string(),
        Value::String("relationship".to_string()),
    );
    object.insert("id".to_string(), Value::Number(relationship.id.into()));
    object.insert(
        "element_id".to_string(),
        relationship
            .element_id
            .as_deref()
            .map(|element_id| Value::String(element_id.to_string()))
            .unwrap_or(Value::Null),
    );
    object.insert(
        "type".to_string(),
        Value::String(relationship.rel_type.to_string()),
    );
    object.insert(
        "start_id".to_string(),
        Value::Number(relationship.start_node_id.into()),
    );
    object.insert(
        "end_id".to_string(),
        Value::Number(relationship.end_node_id.into()),
    );
    object.insert("properties".to_string(), Value::Object(properties));
    if let Some(element_id) = &relationship.start_element_id {
        object.insert(
            "start_element_id".to_string(),
            Value::String(element_id.to_string()),
        );
    }
    if let Some(element_id) = &relationship.end_element_id {
        object.insert(
            "end_element_id".to_string(),
            Value::String(element_id.to_string()),
        );
    }
    Value::Object(object)
}

/// ISO 8601 expanded year: at least four digits, with `-` for negative years
/// and `+` only for years above 9999.
fn format_cli_year(year: i64) -> String {
    if (0..=9999).contains(&year) {
        format!("{year:04}")
    } else if year < 0 {
        format!("-{:04}", year.unsigned_abs())
    } else {
        format!("+{year}")
    }
}

fn format_cli_date_days(days: i64) -> String {
    let (year, month, day) = voyager_drivers::value::days_to_ymd(days);
    format!("{}-{month:02}-{day:02}", format_cli_year(year as i64))
}

fn format_cli_local_datetime(seconds: i64, nanoseconds: u32) -> String {
    let days = seconds.div_euclid(86_400);
    let secs_of_day = seconds.rem_euclid(86_400);
    let (year, month, day) = voyager_drivers::value::days_to_ymd(days);
    let hour = secs_of_day / 3_600;
    let minute = (secs_of_day % 3_600) / 60;
    let second = secs_of_day % 60;
    let fraction = if nanoseconds == 0 {
        String::new()
    } else if nanoseconds.is_multiple_of(1_000_000) {
        format!(".{:03}", nanoseconds / 1_000_000)
    } else if nanoseconds.is_multiple_of(1_000) {
        format!(".{:06}", nanoseconds / 1_000)
    } else {
        format!(".{nanoseconds:09}")
    };
    format!(
        "{}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}{fraction}",
        format_cli_year(year as i64)
    )
}

/// Rewrites the year component of an ISO-8601 date/datetime string to the
/// expanded form (for example `-001-...` becomes `-0001-...`).
fn fix_iso_year(text: &str) -> String {
    let search_start = usize::from(text.starts_with('-'));
    let Some(relative_end) = text[search_start..].find('-') else {
        return text.to_string();
    };
    let year_end = search_start + relative_end;
    let Ok(year) = text[..year_end].parse::<i64>() else {
        return text.to_string();
    };
    format!("{}{}", format_cli_year(year), &text[year_end..])
}

fn row_object(columns: &[String], row: &[voyager_drivers::ResultValue]) -> Value {
    let mut object = Map::new();
    for (index, column) in columns.iter().enumerate() {
        let value = row.get(index).map(output_json).unwrap_or(Value::Null);
        object.insert(column.clone(), value);
    }
    Value::Object(object)
}

pub(crate) fn cell_text(value: &voyager_drivers::ResultValue, null: &str) -> String {
    use voyager_drivers::ResultValue;
    match value {
        ResultValue::Null => null.to_string(),
        ResultValue::Float(number) => match non_finite_token(*number) {
            Some(token) => token.to_string(),
            None => render_cli_json(&output_json(value)),
        },
        ResultValue::Str(value) | ResultValue::Decimal(value) => value.to_string(),
        ResultValue::TypedText(value) => value.text.to_string(),
        ResultValue::Json(raw) => match serde_json::from_str::<Value>(raw) {
            Ok(Value::String(text)) => text,
            _ => raw.to_string(),
        },
        ResultValue::Uuid(_)
        | ResultValue::Date(_)
        | ResultValue::LocalTime(_)
        | ResultValue::Time { .. }
        | ResultValue::LocalDateTime { .. }
        | ResultValue::DateTime(_)
        | ResultValue::Duration(_) => match output_json(value) {
            Value::String(text) => text,
            other => other.to_string(),
        },
        other => render_cli_json(&output_json(other)),
    }
}

/// Renders a JSON value for a table or CSV cell, spelling the non-finite float
/// sentinel as `NaN` / `Infinity` / `-Infinity` instead of an object.
fn render_cli_json(value: &Value) -> String {
    match value {
        Value::Object(map)
            if map.len() == 1 && map.get("$voyager_float").is_some_and(Value::is_string) =>
        {
            map.get("$voyager_float")
                .and_then(Value::as_str)
                .unwrap_or("NaN")
                .to_string()
        }
        Value::Array(items) => format!(
            "[{}]",
            items
                .iter()
                .map(render_cli_json)
                .collect::<Vec<_>>()
                .join(",")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(key, item)| format!(
                    "{}:{}",
                    serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string()),
                    render_cli_json(item)
                ))
                .collect::<Vec<_>>()
                .join(",")
        ),
        other => serde_json::to_string(other).unwrap_or_default(),
    }
}

/// CSV neutralisation for spreadsheet formula prefixes on text cells.
fn neutralise_csv_formula(text: &str) -> String {
    if text.starts_with(['=', '+', '-', '@', '\t', '\r']) {
        format!("'{text}")
    } else {
        text.to_string()
    }
}

/// Returns the CSV cell text for one result value. Only genuine text values are
/// formula-neutralised; numeric and temporal cells keep their leading sign.
fn csv_cell(value: &voyager_drivers::ResultValue) -> String {
    use voyager_drivers::ResultValue;
    let text = cell_text(value, "");
    if matches!(
        value,
        ResultValue::Str(_) | ResultValue::TypedText(_) | ResultValue::Json(_)
    ) {
        neutralise_csv_formula(&text)
    } else {
        text
    }
}

pub(crate) fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

pub(crate) fn write_sink(sink: &mut RowSink, text: &str) -> Result<(), Failure> {
    sink.write_all(text.as_bytes())
        .map_err(|error| sink_error(sink, error))
}

pub(crate) fn parse_engine_target(command: &str, raw: &str) -> Result<EngineTarget, Failure> {
    EngineTarget::parse(raw, None).map_err(|_| {
        Failure::new(
            voyager_ogm::ErrorCode::InvalidInput,
            format!(
                "unknown engine '{raw}'; choose from: postgres_pgq, duck_pgq, age, neo4j_community, neo4j_enterprise, memgraph, falkordb"
            ),
        )
        .with_command(command)
        .with_context("engine", Value::String(raw.to_string()))
    })
}

/// Validates `--engine-version` as `MAJOR.MINOR.PATCH` ASCII digits with an optional
/// leading `v`, regardless of which engine profile was selected.
pub(crate) fn validate_engine_version_arg(command: &str, raw: &str) -> Result<(), Failure> {
    let digits = raw
        .strip_prefix('v')
        .or_else(|| raw.strip_prefix('V'))
        .unwrap_or(raw);
    let mut parts = digits.split('.');
    let valid = matches!(
        (parts.next(), parts.next(), parts.next(), parts.next()),
        (Some(major), Some(minor), Some(patch), None)
            if [major, minor, patch]
                .iter()
                .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
    );
    if valid {
        return Ok(());
    }
    Err(Failure::new(
        voyager_ogm::ErrorCode::InvalidInput,
        format!(
            "invalid --engine-version '{raw}': expected MAJOR.MINOR.PATCH with digits and an optional leading 'v' (for example 4.24.0 or v6.0.4)"
        ),
    )
    .with_command(command)
    .with_context("engine_version", Value::String(raw.to_string())))
}

pub(crate) fn parse_duration(raw: &str) -> Result<Duration, Failure> {
    let raw = raw.trim();
    let split = raw
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(raw.len());
    let (number, suffix) = raw.split_at(split);
    let value: f64 = number
        .parse()
        .map_err(|_| usage_error(format!("--timeout '{raw}' is not a duration")))?;
    if value <= 0.0 {
        return Err(usage_error("--timeout must be greater than zero"));
    }
    let seconds = match suffix.trim().to_ascii_lowercase().as_str() {
        "" | "s" => value,
        "ms" => value / 1000.0,
        "m" => value * 60.0,
        "h" => value * 3600.0,
        other => {
            return Err(usage_error(format!(
                "--timeout unit '{other}' is not supported; use ms, s, m, or h"
            )));
        }
    };
    if !seconds.is_finite() || seconds <= 0.0 {
        return Err(usage_error(
            "--timeout is out of range; use a finite duration",
        ));
    }
    Duration::try_from_secs_f64(seconds)
        .map_err(|_| usage_error("--timeout is out of range; use a finite duration"))
}

pub(crate) fn row_cap(
    limit: Option<u64>,
    all: bool,
    to_file: bool,
    default_limit: u64,
) -> Option<u64> {
    match (limit, all) {
        (Some(0), _) => None,
        (Some(limit), _) => Some(limit),
        (None, true) => None,
        (None, false) if to_file => None,
        (None, false) if default_limit == 0 => None,
        (None, false) => Some(default_limit),
    }
}

pub(crate) fn connection_uses_age(connection: &ResolvedConnection) -> bool {
    connection.parsed.uses_age() || connection.cfg.effective.dialect.eq_ignore_ascii_case("age")
}

pub(crate) fn connect_database(connection: &ResolvedConnection) -> Option<String> {
    if connection.parsed.protocol == voyager_drivers::DatabaseProtocol::Redis {
        connection
            .cfg
            .effective
            .graph_name
            .clone()
            .or_else(|| connection.cfg.effective.database.clone())
    } else {
        connection.cfg.effective.database.clone()
    }
}

pub(crate) struct ExplainResult {
    pub(crate) plan: Value,
    pub(crate) server_info: ServerInfo,
}

struct SpecEngineCheck<'a> {
    parsed: &'a crate::ParsedSpecInput,
    out: &'a OutputWriter,
    explicit_engine: Option<EngineTarget>,
    explicit_engine_version: Option<&'a str>,
}

#[cfg(feature = "shell")]
pub(crate) async fn explain_plan(
    connection: &ResolvedConnection,
    input: &ResolvedInput,
    analyze: bool,
    options: &ExecuteOptions,
) -> Result<ExplainResult, Failure> {
    explain_plan_inner(connection, input, analyze, options, None).await
}

async fn explain_plan_with_spec(
    connection: &ResolvedConnection,
    input: &ResolvedInput,
    analyze: bool,
    options: &ExecuteOptions,
    spec_check: Option<SpecEngineCheck<'_>>,
) -> Result<ExplainResult, Failure> {
    explain_plan_inner(connection, input, analyze, options, spec_check).await
}

async fn explain_plan_inner(
    connection: &ResolvedConnection,
    input: &ResolvedInput,
    analyze: bool,
    options: &ExecuteOptions,
    spec_check: Option<SpecEngineCheck<'_>>,
) -> Result<ExplainResult, Failure> {
    match connection.parsed.protocol {
        voyager_drivers::DatabaseProtocol::Redis => {
            explain_falkordb(connection, input, analyze, options, spec_check).await
        }
        voyager_drivers::DatabaseProtocol::Bolt => {
            if !analyze && explicit_falkordb_dialect(connection) {
                return Err(falkordb_bolt_explain_unsupported());
            }
            let mut conn = connect_plan_connection(connection).await?;
            let server_info = conn.server_info();
            if let Some(check) = spec_check
                && let Err(failure) = validate_post_connect_spec(
                    "explain",
                    connection,
                    check.parsed,
                    check.out,
                    check.explicit_engine,
                    check.explicit_engine_version,
                    PostConnectServerInfo::known(&server_info),
                )
            {
                let _ = conn.close().await;
                return Err(failure);
            }
            if !analyze && is_falkordb_server_info(&server_info) {
                let _ = conn.close().await;
                return Err(falkordb_bolt_explain_unsupported());
            }
            let statement = format!(
                "{} {}",
                if analyze { "PROFILE" } else { "EXPLAIN" },
                input.statement
            );
            let result = execute_plan_statement(
                &mut *conn,
                &statement,
                &input.params,
                options,
                false,
                false,
            )
            .await;
            let _ = conn.close().await;
            let (rows, summary_plan) = result?;
            let plan = if let Some(plan) = summary_plan {
                serde_json::from_str(&plan).unwrap_or(Value::Null)
            } else {
                Value::Array(rows.into_iter().flat_map(plan_cells).collect())
            };
            Ok(ExplainResult { plan, server_info })
        }
        voyager_drivers::DatabaseProtocol::Postgres => {
            // Keep the client splitter as an early, friendlier error before sending the
            // statement through PostgreSQL's extended query protocol (`Parse`/`Bind`/`Execute`),
            // where the server itself also rejects more than one command.
            let scan = scan_explain_sql(&input.statement);
            if scan.statement_count > 1 {
                let message = "PostgreSQL input must contain exactly one statement; refusing to run a second statement";
                return Err(
                    Failure::new(voyager_ogm::ErrorCode::ReadOnlyViolation, message)
                        .with_command("explain")
                        .with_context("statement_count", Value::from(scan.statement_count)),
                );
            }
            if scan.has_tx_control {
                let message = "transaction-control statements are refused in explain input";
                return Err(
                    Failure::new(voyager_ogm::ErrorCode::ReadOnlyViolation, message)
                        .with_command("explain"),
                );
            }
            let format = if analyze {
                "EXPLAIN (ANALYZE, FORMAT JSON)"
            } else {
                "EXPLAIN (FORMAT JSON)"
            };
            let statement = format!("{format} {}", input.statement);
            let (rows, _, server_info) = execute_plan_rows(
                connection,
                &statement,
                &input.params,
                options,
                !analyze,
                true,
            )
            .await?;
            let mut plan = rows
                .iter()
                .flat_map(|row| plan_cells(row.clone()))
                .find_map(|value| match value {
                    Value::String(text) => serde_json::from_str(&text).ok(),
                    Value::Object(_) | Value::Array(_) => Some(value),
                    _ => None,
                })
                .unwrap_or_else(|| {
                    Value::Array(
                        rows.iter()
                            .flat_map(|row| plan_cells(row.clone()))
                            .collect(),
                    )
                });
            if let Value::Array(items) = &mut plan
                && items.len() == 1
                && matches!(items.first(), Some(Value::Object(_)))
            {
                plan = items.pop().unwrap_or(Value::Null);
            }
            Ok(ExplainResult { plan, server_info })
        }
        voyager_drivers::DatabaseProtocol::DuckDb | _ => Err(Failure::new(
            voyager_ogm::ErrorCode::UnsupportedFeature,
            "DuckDB is embedded and is not reachable over a network URI",
        )
        .with_command("explain")),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExplainSqlScan {
    statement_count: usize,
    has_tx_control: bool,
}

fn is_explain_tx_control_tokens(first_ident: Option<&str>, second_is_transaction: bool) -> bool {
    let Some(first) = first_ident else {
        return false;
    };
    if first.eq_ignore_ascii_case("BEGIN")
        || first.eq_ignore_ascii_case("START")
        || first.eq_ignore_ascii_case("COMMIT")
        || first.eq_ignore_ascii_case("END")
        || first.eq_ignore_ascii_case("ABORT")
        || first.eq_ignore_ascii_case("ROLLBACK")
        || first.eq_ignore_ascii_case("SAVEPOINT")
        || first.eq_ignore_ascii_case("RELEASE")
    {
        return true;
    }
    if first.eq_ignore_ascii_case("SET") || first.eq_ignore_ascii_case("PREPARE") {
        return second_is_transaction;
    }
    false
}

fn scan_explain_sql(sql: &str) -> ExplainSqlScan {
    let mut statement_count = 0usize;
    let mut has_tx_control = false;
    let mut first_ident: Option<&str> = None;
    let mut second_is_transaction = false;
    let mut token_count = 0usize;

    let finish_stmt = |statement_count: &mut usize,
                       has_tx_control: &mut bool,
                       first_ident: &mut Option<&str>,
                       second_is_transaction: &mut bool,
                       token_count: &mut usize| {
        if *token_count > 0 {
            *statement_count += 1;
            if is_explain_tx_control_tokens(*first_ident, *second_is_transaction) {
                *has_tx_control = true;
            }
            *first_ident = None;
            *second_is_transaction = false;
            *token_count = 0;
        }
    };

    for tok in voyager_lex::Lexer::new(sql, voyager_lex::DialectConfig::SQL_POSTGRES) {
        match tok.kind {
            voyager_lex::TokenKind::Whitespace
            | voyager_lex::TokenKind::Newline
            | voyager_lex::TokenKind::LineComment
            | voyager_lex::TokenKind::BlockComment { .. }
            | voyager_lex::TokenKind::Error(_) => {}
            voyager_lex::TokenKind::Semicolon => {
                finish_stmt(
                    &mut statement_count,
                    &mut has_tx_control,
                    &mut first_ident,
                    &mut second_is_transaction,
                    &mut token_count,
                );
            }
            kind => {
                let text = tok.text(sql);
                if token_count == 0 && kind == voyager_lex::TokenKind::Ident {
                    first_ident = Some(text);
                } else if token_count == 1
                    && kind == voyager_lex::TokenKind::Ident
                    && text.eq_ignore_ascii_case("TRANSACTION")
                {
                    second_is_transaction = true;
                }
                token_count += 1;
            }
        }
    }
    finish_stmt(
        &mut statement_count,
        &mut has_tx_control,
        &mut first_ident,
        &mut second_is_transaction,
        &mut token_count,
    );

    ExplainSqlScan {
        statement_count,
        has_tx_control,
    }
}

fn explicit_falkordb_dialect(connection: &ResolvedConnection) -> bool {
    connection
        .cfg
        .effective
        .dialect
        .parse::<voyager_ogm::Dialect>()
        .is_ok_and(|dialect| matches!(dialect, voyager_ogm::Dialect::FalkorDb))
}

fn is_falkordb_server_info(info: &ServerInfo) -> bool {
    info.product
        .as_deref()
        .is_some_and(|product| product.eq_ignore_ascii_case("FalkorDB"))
}

fn falkordb_bolt_explain_unsupported() -> Failure {
    Failure::new(
        voyager_ogm::ErrorCode::UnsupportedFeature,
        "FalkorDB over Bolt has no plan-only EXPLAIN; use the redis:// URI for GRAPH.EXPLAIN",
    )
    .with_command("explain")
}

async fn connect_plan_connection(
    connection: &ResolvedConnection,
) -> Result<Box<dyn AsyncConnection>, Failure> {
    voyager_drivers::connect_any_with_options(
        &connection.parsed.raw,
        ConnectOptions::new()
            .with_age(connection_uses_age(connection))
            .with_database(connect_database(connection))
            .with_read_only(connection.read_only),
    )
    .await
    .map_err(|error| net_failure("explain", error))
}

async fn execute_plan_statement(
    conn: &mut dyn AsyncConnection,
    statement: &str,
    params: &HashMap<String, ParamValue>,
    options: &ExecuteOptions,
    rollback_after: bool,
    single_statement_protocol: bool,
) -> Result<(Vec<Vec<voyager_drivers::ResultValue>>, Option<String>), Failure> {
    if rollback_after && let Err(error) = conn.begin_transaction().await {
        return Err(net_failure("explain", error));
    }
    let exec_res = if single_statement_protocol {
        conn.execute_single_statement_with_options(statement, params, ResultMode::Rows, options)
            .await
    } else {
        conn.execute_with_options(statement, params, ResultMode::Rows, options)
            .await
    };
    let result = exec_res
        .map_err(|error| net_failure_with_statement("explain", error, statement))
        .map(|result| {
            let plan = result.summary.plan.clone();
            let rows = result
                .result_rows
                .map(|rows| (*rows).clone())
                .unwrap_or_default();
            (rows, plan)
        });
    if rollback_after {
        let _ = conn.rollback_transaction().await;
    }
    result
}

async fn execute_plan_rows(
    connection: &ResolvedConnection,
    statement: &str,
    params: &HashMap<String, ParamValue>,
    options: &ExecuteOptions,
    rollback_after: bool,
    single_statement_protocol: bool,
) -> Result<
    (
        Vec<Vec<voyager_drivers::ResultValue>>,
        Option<String>,
        ServerInfo,
    ),
    Failure,
> {
    let mut conn = connect_plan_connection(connection).await?;
    let server_info = conn.server_info();
    let result = execute_plan_statement(
        &mut *conn,
        statement,
        params,
        options,
        rollback_after,
        single_statement_protocol,
    )
    .await;
    let _ = conn.close().await;
    let (rows, plan) = result?;
    Ok((rows, plan, server_info))
}

fn plan_cells(row: Vec<voyager_drivers::ResultValue>) -> Vec<Value> {
    row.into_iter()
        .map(|value| value.to_canonical_json())
        .collect()
}

/// One documented `explain -f json` `plan` shape: always a JSON array.
///
/// Engines with a structured plan contribute a single plan-node object (Neo4j,
/// PostgreSQL, Apache AGE, SQL/PGQ) and text-only plans keep their lines as
/// strings (Memgraph) or one string (FalkorDB). An absent plan is `[]`.
fn normalize_plan(plan: Value) -> Value {
    match plan {
        Value::Array(_) => plan,
        Value::Null => Value::Array(Vec::new()),
        other => Value::Array(vec![other]),
    }
}

pub(crate) fn plan_rows(plan: &Value) -> Vec<String> {
    match plan {
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::String(text) => text.clone(),
                other => serde_json::to_string_pretty(other).unwrap_or_default(),
            })
            .collect(),
        Value::Object(_) => serde_json::to_string_pretty(plan)
            .map(|text| vec![text])
            .unwrap_or_default(),
        Value::Null => Vec::new(),
        other => vec![other.to_string()],
    }
}

#[cfg(feature = "redis")]
async fn explain_falkordb(
    connection: &ResolvedConnection,
    input: &ResolvedInput,
    analyze: bool,
    options: &ExecuteOptions,
    spec_check: Option<SpecEngineCheck<'_>>,
) -> Result<ExplainResult, Failure> {
    let mut conn = voyager_drivers::RedisConnection::connect(&connection.parsed)
        .await
        .map_err(|error| net_failure("explain", error))?;
    let server_info = voyager_drivers::AsyncConnection::server_info(&conn);
    if let Some(check) = spec_check
        && let Err(failure) = validate_post_connect_spec(
            "explain",
            connection,
            check.parsed,
            check.out,
            check.explicit_engine,
            check.explicit_engine_version,
            PostConnectServerInfo::known(&server_info),
        )
    {
        let _ = conn.close().await;
        return Err(failure);
    }
    // GRAPH.PROFILE executes the statement and has no read-only server-side mode.
    // On a read-only profile, refuse unless the compiled input proves a pure Read
    // under FalkorDB rules and declares contains_mutation == Some(false).
    let allow_analyze_on_ro = if connection.read_only && analyze {
        input.compiled.as_ref().is_some_and(|compiled| {
            let verdict = classify_compiled_for_exec(
                compiled,
                &input.params,
                GovernanceTarget::CypherFalkorDb,
            );
            verdict.class == StatementClass::Read
                && !verdict.contains_mutation
                && compiled.contains_mutation == Some(false)
        })
    } else {
        true
    };
    if !allow_analyze_on_ro {
        let _ = conn.close().await;
        return Err(Failure::new(
            voyager_ogm::ErrorCode::ReadOnlyViolation,
            "--analyze uses FalkorDB GRAPH.PROFILE, which executes the statement and has no read-only server-side mode; pass --compiled with a verified read-only statement instead",
        )
        .with_command("explain")
        .with_context("clause", Value::String("GRAPH.PROFILE".to_string())));
    }
    conn.set_read_only(connection.read_only && (!analyze || !allow_analyze_on_ro));
    let graph = connection
        .parsed
        .params
        .get("graph")
        .cloned()
        .or_else(|| connection.parsed.database.clone())
        .unwrap_or_else(|| conn.default_graph().to_string());
    let response = conn
        .graph_explain_with_options(
            &graph,
            &input.statement,
            &input.params,
            analyze,
            options.timeout,
            options.cancel.as_ref(),
        )
        .await
        .map_err(|error| net_failure_with_statement("explain", error, &input.statement));
    let _ = conn.close().await;
    let response = response?;
    Ok(ExplainResult {
        plan: resp_plan_value(&response),
        server_info,
    })
}

#[cfg(not(feature = "redis"))]
async fn explain_falkordb(
    _connection: &ResolvedConnection,
    _input: &ResolvedInput,
    _analyze: bool,
    _options: &ExecuteOptions,
    _spec_check: Option<SpecEngineCheck<'_>>,
) -> Result<ExplainResult, Failure> {
    Err(Failure::new(
        voyager_ogm::ErrorCode::UnsupportedFeature,
        "this build has no FalkorDB support (enable the redis Cargo feature)",
    )
    .with_command("explain"))
}

#[cfg(feature = "redis")]
fn resp_plan_value(value: &voyager_drivers::RespValue) -> Value {
    use voyager_drivers::RespValue;
    match value {
        RespValue::Array(Some(items)) | RespValue::Set(items) | RespValue::Push(items) => {
            Value::Array(items.iter().map(resp_plan_value).collect())
        }
        RespValue::Map(pairs) => {
            let mut object = Map::new();
            for (key, value) in pairs {
                object.insert(key.to_string_lossy(), resp_plan_value(value));
            }
            Value::Object(object)
        }
        RespValue::BulkString(Some(bytes)) => {
            Value::String(String::from_utf8_lossy(bytes).into_owned())
        }
        RespValue::BulkString(None) | RespValue::Null => Value::Null,
        RespValue::Integer(value) => Value::Number((*value).into()),
        RespValue::Double(value) => serde_json::Number::from_f64(*value)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        RespValue::Boolean(value) => Value::Bool(*value),
        other => Value::String(other.to_string_lossy()),
    }
}

fn redact_error_text(code: voyager_ogm::ErrorCode, text: &str) -> String {
    match code {
        voyager_ogm::ErrorCode::InvalidUri
        | voyager_ogm::ErrorCode::ConnectionFailed
        | voyager_ogm::ErrorCode::AuthenticationFailed
        | voyager_ogm::ErrorCode::TlsError
        | voyager_ogm::ErrorCode::Timeout
        | voyager_ogm::ErrorCode::PoolExhausted => {
            voyager_drivers::redact::redact_connection_credentials(text)
        }
        _ => voyager_drivers::redact::redact_uri_credentials(text),
    }
}

pub(crate) fn net_failure(command: &str, error: voyager_drivers::NetError) -> Failure {
    net_failure_inner(command, error, None)
}

pub(crate) fn net_failure_with_statement(
    command: &str,
    error: voyager_drivers::NetError,
    statement: &str,
) -> Failure {
    net_failure_inner(command, error, Some(statement))
}

fn net_failure_inner(
    command: &str,
    error: voyager_drivers::NetError,
    known_statement: Option<&str>,
) -> Failure {
    let code = error.code();
    let message = redact_error_text(code, &error.to_string());
    let mut failure = Failure::new(code, message).with_command(command);
    if let Some(details) = error.database_details() {
        if let Some(statement) = &details.statement {
            let statement = voyager_drivers::redact::redact_uri_credentials(statement);
            failure = failure.with_statement(statement);
        }
        if let Some(hint) = &details.hint {
            let hint = redact_error_text(code, hint);
            failure = failure.with_hint(hint);
        }
        if let Some(position) = &details.position {
            failure = failure.with_position(json!({
                "offset": position.offset,
                "line": position.line,
                "column": position.column,
            }));
        }
    } else if let Some(statement) = known_statement.filter(|_| {
        !matches!(
            code,
            voyager_ogm::ErrorCode::InvalidUri
                | voyager_ogm::ErrorCode::ConnectionFailed
                | voyager_ogm::ErrorCode::AuthenticationFailed
                | voyager_ogm::ErrorCode::PoolExhausted
                | voyager_ogm::ErrorCode::TlsError
                | voyager_ogm::ErrorCode::MissingCredentials
                | voyager_ogm::ErrorCode::Cancelled
                | voyager_ogm::ErrorCode::UnsupportedOption
        )
    }) {
        let statement = voyager_drivers::redact::redact_uri_credentials(statement);
        failure = failure.with_statement(statement);
    }
    failure
}

#[cfg(test)]
fn render_statement_position(
    statement: &str,
    details: &voyager_drivers::DatabaseErrorDetails,
) -> String {
    let Some(position) = &details.position else {
        return format!("statement: {statement}");
    };
    let line = position.line.unwrap_or(1).max(1) as usize;
    let column = position.column.unwrap_or(1).max(1) as usize;
    let line_text = statement
        .lines()
        .nth(line.saturating_sub(1))
        .unwrap_or(statement);
    format!(
        "  {line} | {line_text}\n    | {}^",
        " ".repeat(column.saturating_sub(1))
    )
}

pub(crate) fn usage_error(message: impl Into<String>) -> Failure {
    Failure::new(voyager_ogm::ErrorCode::InvalidInput, message)
}

fn input_document_error(message: impl Into<String>) -> Failure {
    Failure::new(voyager_ogm::ErrorCode::InvalidSpec, message)
}

pub(crate) enum RowSink {
    Stdout {
        command: &'static str,
        stdout: io::Stdout,
    },
    File {
        command: &'static str,
        path: PathBuf,
        writer: crate::output::AtomicFileWriter,
    },
}

impl RowSink {
    #[cfg(test)]
    pub(crate) fn new(output: Option<&Path>) -> io::Result<Self> {
        Self::new_for("exec", output)
    }

    pub(crate) fn new_for(command: &'static str, output: Option<&Path>) -> io::Result<Self> {
        match output {
            None => Ok(Self::Stdout {
                command,
                stdout: io::stdout(),
            }),
            Some(path) => Ok(Self::File {
                command,
                path: path.to_path_buf(),
                writer: crate::output::open_atomic_file(path)?,
            }),
        }
    }

    fn is_stdout(&self) -> bool {
        matches!(self, Self::Stdout { .. })
    }

    fn path(&self) -> Option<&Path> {
        match self {
            Self::Stdout { .. } => None,
            Self::File { path, .. } => Some(path.as_path()),
        }
    }

    fn command(&self) -> &'static str {
        match self {
            Self::Stdout { command, .. } | Self::File { command, .. } => command,
        }
    }

    pub(crate) fn write_all(&mut self, bytes: &[u8]) -> io::Result<()> {
        match self {
            Self::Stdout { stdout, .. } => stdout.write_all(bytes),
            Self::File { writer, .. } => writer.write_all(bytes),
        }
    }

    pub(crate) fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Stdout { stdout, .. } => stdout.flush(),
            Self::File { writer, .. } => writer.flush(),
        }
    }

    pub(crate) fn commit(&mut self) -> io::Result<()> {
        match self {
            Self::Stdout { stdout, .. } => stdout.flush(),
            Self::File { writer, .. } => writer.commit(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::{EXIT_DATA_OR_CHECK, EXIT_USAGE};
    use std::fs;
    use voyager_drivers::value::ColumnHint;

    #[test]
    fn duration_units_and_plain_seconds() {
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_duration("2s").unwrap(), Duration::from_secs(2));
        assert_eq!(parse_duration("1.5m").unwrap(), Duration::from_secs(90));
        assert_eq!(parse_duration("1").unwrap(), Duration::from_secs(1));
        assert!(parse_duration("0s").is_err());
        assert!(parse_duration("3d").is_err());
    }

    #[test]
    fn out_of_range_timeout_is_a_coded_usage_error() {
        let error = parse_duration(&"9".repeat(400)).expect_err("overflow must fail");
        assert_eq!(error.exit_code(), EXIT_USAGE, "{error:?}");
        assert_eq!(error.error_code, voyager_ogm::ErrorCode::InvalidInput);
    }

    #[test]
    fn row_cap_respects_file_and_explicit_limit() {
        assert_eq!(row_cap(None, false, false, 100), Some(100));
        assert_eq!(row_cap(None, false, false, 0), None);
        assert_eq!(row_cap(None, false, true, 100), None);
        assert_eq!(row_cap(None, true, false, 100), None);
        assert_eq!(row_cap(Some(0), false, false, 100), None);
        assert_eq!(row_cap(Some(5), false, true, 100), Some(5));
    }

    #[test]
    fn csv_fields_escape_separators_quotes_and_newlines() {
        assert_eq!(csv_field("plain"), "plain");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("a\"b"), "\"a\"\"b\"");
        assert_eq!(csv_field("a\nb"), "\"a\nb\"");
    }

    #[test]
    fn json_literals_round_trip_into_compiled_parameters() {
        let value = json!({"n": 3, "name": "x", "items": [true, null]});
        let literal = json_to_literal(&value);
        assert!(matches!(literal, LiteralValue::Map(_)));
    }

    #[test]
    fn row_object_uses_projected_columns_and_canonical_values() {
        let columns = vec!["x".to_string(), "y".to_string()];
        let row = vec![
            voyager_drivers::ResultValue::Int(1),
            voyager_drivers::ResultValue::Str("a".into()),
        ];
        assert_eq!(row_object(&columns, &row), json!({"x": 1, "y": "a"}));
    }

    #[test]
    fn duplicate_columns_are_disambiguated_deterministically() {
        let columns = vec![
            "x".to_string(),
            "x".to_string(),
            "x_2".to_string(),
            "x".to_string(),
        ];
        assert_eq!(
            disambiguate_columns(&columns),
            (
                vec![
                    "x".to_string(),
                    "x_2".to_string(),
                    "x_2_2".to_string(),
                    "x_3".to_string()
                ],
                true
            )
        );
    }

    #[test]
    fn csv_text_forms_are_plain_for_temporal_uuid_and_json_strings() {
        use voyager_drivers::ResultValue;
        assert_eq!(cell_text(&ResultValue::Date(0), ""), "1970-01-01");
        assert_eq!(
            cell_text(
                &ResultValue::Uuid([1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16,]),
                ""
            ),
            "01020304-0506-0708-090a-0b0c0d0e0f10"
        );
        assert_eq!(
            cell_text(
                &ResultValue::LocalDateTime {
                    seconds: 0,
                    nanoseconds: 0,
                },
                ""
            ),
            "1970-01-01T00:00:00"
        );
        assert_eq!(
            cell_text(
                &ResultValue::Duration(Box::new(voyager_drivers::value::DurationParts {
                    months: 1,
                    days: 2,
                    seconds: 3,
                    nanoseconds: 0,
                })),
                ""
            ),
            "P1M2DT3S"
        );
        assert_eq!(
            cell_text(&ResultValue::Json("\"plain text\"".into()), ""),
            "plain text"
        );
        assert_eq!(
            cell_text(&ResultValue::Json("{\"a\":1}".into()), ""),
            "{\"a\":1}"
        );
    }

    #[test]
    fn text_error_caret_points_at_the_reported_position() {
        let details = voyager_drivers::DatabaseErrorDetails::new("syntax error")
            .with_statement("MATCH (n) RETRUN n")
            .with_position(voyager_drivers::NotificationPosition::new(
                Some(10),
                None,
                None,
            ));
        let rendered = render_statement_position("MATCH (n) RETRUN n", &details);
        assert_eq!(rendered, "  1 | MATCH (n) RETRUN n\n    |           ^");
    }

    #[test]
    fn database_error_message_and_hint_are_redacted() {
        let details = voyager_drivers::DatabaseErrorDetails::new(
            "connection to bolt://user:supersecret@host failed (SQLSTATE 42601)",
        )
        .with_statement("RETURN 'bolt://user:supersecret@host'")
        .with_hint("retry bolt://user:supersecret@host");
        let failure = net_failure(
            "exec",
            voyager_drivers::NetError::DatabaseError(Box::new(details)),
        );
        assert!(
            !failure.message.contains("supersecret"),
            "{}",
            failure.message
        );
        assert!(
            !failure.format_text().contains("supersecret"),
            "{}",
            failure.format_text()
        );
        let hint = failure.hint.as_deref().expect("hint");
        assert!(!hint.contains("supersecret"), "{hint}");
        let statement = failure.statement.as_deref().expect("statement");
        assert!(!statement.contains("supersecret"), "{statement}");
    }

    fn compiled_destructive() -> CompiledQuery {
        let mut compiled =
            CompiledQuery::new("MATCH (n) DETACH DELETE n".to_string(), HashMap::new());
        compiled.contains_mutation = Some(true);
        compiled.contains_destructive_mutation = Some(true);
        compiled.mutation_clause = Some("DETACH DELETE".to_string());
        compiled.destructive_clause = Some("DETACH DELETE".to_string());
        compiled
    }

    fn connection_from_config(text: &str) -> ResolvedConnection {
        let dir = test_temp_dir();
        fs::write(dir.join("voyager.toml"), text).expect("config");
        let cfg = voyager_ogm::config::load_project_config(
            &voyager_ogm::config::ConfigLoadOptions::new()
                .with_start_dir(Some(dir.clone()))
                .with_profile(Some("p".to_string()))
                .with_ignore_process_env(true),
        )
        .expect("load config");
        let _ = fs::remove_dir_all(&dir);
        let read_only = cfg.effective.read_only;
        let uri = cfg.effective.uri.as_deref().unwrap_or("bolt://localhost");
        let parsed = ParsedUri::parse(uri).expect("URI");
        ResolvedConnection {
            cfg,
            parsed,
            read_only,
        }
    }

    #[test]
    fn bolt_handshake_product_overrides_explicit_dialect_for_guardrails() {
        let memgraph_dialect = connection_from_config(
            "[profiles.p]\nuri = \"bolt://localhost\"\ndialect = \"memgraph\"\n",
        );
        let falkor =
            governance_target_with_engine(&memgraph_dialect, Some("FalkorDB/4.14.0"), true);
        assert_eq!(falkor, GovernanceTarget::CypherFalkorDb);
        assert!(!read_only_server_enforced(&memgraph_dialect, falkor));

        let iso = connection_from_config(
            "[profiles.p]\nuri = \"bolt://localhost\"\ndialect = \"iso_gql\"\n",
        );
        assert_eq!(
            governance_target_with_engine(&iso, Some("FalkorDB/6.0"), true),
            GovernanceTarget::CypherFalkorDb
        );
        assert_eq!(
            governance_target_with_engine(&iso, Some("Memgraph/3.14.0"), true),
            GovernanceTarget::CypherMemgraph
        );

        let falkor_dialect = connection_from_config(
            "[profiles.p]\nuri = \"bolt://localhost\"\ndialect = \"falkordb\"\n",
        );
        let neo4j = governance_target_with_engine(&falkor_dialect, Some("Neo4j/5.26.0"), true);
        assert_eq!(neo4j, GovernanceTarget::CypherNeo4j);
        assert!(read_only_server_enforced(&falkor_dialect, neo4j));

        assert_eq!(
            governance_target_with_engine(&memgraph_dialect, None, true),
            GovernanceTarget::CypherMemgraph
        );
    }

    #[test]
    fn protected_profile_blocks_destructive_compiled_statement() {
        let connection =
            connection_from_config("[profiles.p]\nuri = \"bolt://localhost\"\nprotected = true\n");
        let error = enforce_compiled_governance(&connection, "exec", Some(&compiled_destructive()))
            .expect_err("protected profile must block");
        assert_eq!(
            error.error_code,
            voyager_ogm::ErrorCode::DestructiveOperationBlocked
        );
    }

    #[test]
    fn protected_profile_refuses_raw_destructive_and_unclassifiable_statements() {
        let connection =
            connection_from_config("[profiles.p]\nuri = \"bolt://localhost\"\nprotected = true\n");
        for statement in [
            "MATCH (n:ZzFix540) DETACH DELETE n",
            "MATCH (n:ZzFix540) /* /* */ DETACH DELETE n",
            "MATCH (n:ZzFix540) /* unterminated",
        ] {
            let error = enforce_exec_governance(&connection, &raw_input(statement))
                .expect_err("raw destructive or unclassifiable input must be blocked");
            assert_eq!(
                error.error_code,
                voyager_ogm::ErrorCode::DestructiveOperationBlocked,
                "{statement}"
            );
        }
    }

    #[test]
    fn protected_profile_refuses_unknown_statement_kinds_with_a_dollar_quoted_body() {
        let connection =
            connection_from_config("[profiles.p]\nuri = \"bolt://localhost\"\nprotected = true\n");
        for statement in [
            "DO $$ BEGIN EXECUTE 'DROP TABLE zz_fix540_guard'; END $$",
            "DO $tag$ BEGIN EXECUTE 'DROP TABLE zz_fix540_guard'; END $tag$",
            "EXECUTE 'DROP TABLE zz_fix540_guard'",
            "COPY (SELECT 1) TO STDOUT",
            "PREPARE p AS SELECT 1",
            "SELECT 1; DO $$ BEGIN EXECUTE 'DROP TABLE zz_fix540_guard'; END $$",
        ] {
            let error = enforce_exec_governance(&connection, &raw_input(statement))
                .expect_err("an unclassifiable statement must be blocked");
            assert_eq!(
                error.error_code,
                voyager_ogm::ErrorCode::DestructiveOperationBlocked,
                "{statement}"
            );
        }
    }

    #[test]
    fn protected_profile_allows_read_leading_statements() {
        let bolt_conn =
            connection_from_config("[profiles.p]\nuri = \"bolt://localhost\"\nprotected = true\n");
        for statement in [
            "MATCH (n) RETURN n",
            "MATCH (a)--(b) RETURN count(a)",
            "SHOW TRANSACTIONS",
            "USE neo4j MATCH (n) RETURN n",
            "CALL db.labels()",
            "CALL db.labels() YIELD label RETURN label UNION CALL db.relationshipTypes() YIELD relationshipType RETURN relationshipType",
            "CALL { MATCH (n) RETURN n } RETURN n",
            "CYPHER 25 MATCH (n) RETURN n",
            "LET x = 1 RETURN x",
            "FILTER true RETURN 1",
            "FOR x IN [1, 2] RETURN x",
            "PROFILE RETURN 1",
            "CALL db.index.fulltext.queryNodes('idx', 'q') YIELD node RETURN node",
            "CALL vector_search.search('idx', 1, [1.0]) YIELD node RETURN node",
            "CALL db.idx.fulltext.queryNodes('idx', 'q') YIELD node RETURN node",
        ] {
            enforce_exec_governance(&bolt_conn, &raw_input(statement))
                .unwrap_or_else(|error| panic!("{statement} must stay allowed: {error:?}"));
        }

        let age_conn = connection_from_config(
            "[profiles.p]\nuri = \"age://postgres@localhost/voyager_graph\"\nprotected = true\n",
        );
        for statement in [
            "SELECT 1",
            "SELECT 'a\\' AS s",
            "WITH x AS (SELECT 1) SELECT * FROM x",
            "SELECT * FROM cypher('g', $$MATCH (n) RETURN n$$) AS (a agtype)",
        ] {
            enforce_exec_governance(&age_conn, &raw_input(statement))
                .unwrap_or_else(|error| panic!("{statement} must stay allowed: {error:?}"));
        }
    }

    #[test]
    fn protected_profile_refuses_age_cypher_and_late_procedure_bypasses() {
        let age_conn = connection_from_config(
            "[profiles.p]\nuri = \"age://postgres@localhost/voyager_graph\"\nprotected = true\n",
        );
        for statement in [
            "SELECT * FROM cypher('g', $$MATCH (n) DETACH DELETE n$$) AS (a agtype)",
            "SELECT * FROM ag_catalog.cypher('g', $$MATCH (n) DETACH DELETE n$$) AS (a agtype)",
            "SELECT * FROM ag_catalog.cypher('g', $tag$MATCH (n) DETACH DELETE n$tag$) AS (a agtype)",
            "SELECT * FROM cypher('g', $$CREATE (n)$$) AS (a agtype)",
            "SELECT $$DROP TABLE zz_fix540_dollar$$",
            "WITH d AS (SELECT 'a\\' AS s) DELETE FROM zz_fix540_t",
            "WITH d AS (SELECT 1 AS \"a\\\") DELETE FROM zz_fix540_dq --\"",
            "WITH x$$ AS (DELETE FROM zz_fix540_cte RETURNING *) SELECT 1",
        ] {
            let error = enforce_exec_governance(&age_conn, &raw_input(statement))
                .expect_err("a proven SQL/AGE bypass must be blocked");
            assert_eq!(
                error.error_code,
                voyager_ogm::ErrorCode::DestructiveOperationBlocked,
                "{statement}"
            );
        }

        let bolt_conn =
            connection_from_config("[profiles.p]\nuri = \"bolt://localhost\"\nprotected = true\n");
        for statement in [
            "CALL dbms.killTransaction(\"x\")",
            "CALL dbms.killQuery(\"x\")",
            "RETURN 1 UNION CALL apoc.schema.assert({},{}) YIELD label RETURN label",
            "MATCH (n) CALL apoc.schema.assert({},{})",
            "MATCH (n) CALL dbms.killTransaction('x')",
            "MATCH (a)--(b) DETACH DELETE a",
            "MATCH (n) SET n.p = null",
            "MATCH (n) SET n = {}",
            "CALL { WITH n SET n = {} } IN TRANSACTIONS",
        ] {
            let error = enforce_exec_governance(&bolt_conn, &raw_input(statement))
                .expect_err("a proven Cypher bypass must be blocked");
            assert_eq!(
                error.error_code,
                voyager_ogm::ErrorCode::DestructiveOperationBlocked,
                "{statement}"
            );
        }
    }

    #[test]
    fn protected_profile_allows_raw_reads_and_allow_destructive() {
        let mut connection =
            connection_from_config("[profiles.p]\nuri = \"bolt://localhost\"\nprotected = true\n");
        enforce_exec_governance(&connection, &raw_input("MATCH (n:ZzFix540) RETURN n"))
            .expect("a raw read stays allowed on a protected profile");
        let destructive = raw_input("MATCH (n:ZzFix540) DETACH DELETE n");
        let error = enforce_exec_governance(&connection, &destructive)
            .expect_err("destructive raw input must be blocked");
        assert_eq!(
            error.error_code,
            voyager_ogm::ErrorCode::DestructiveOperationBlocked
        );
        connection.cfg.effective.allow_destructive = true;
        enforce_exec_governance(&connection, &destructive)
            .expect("--allow-destructive lifts the protected block");
    }

    #[test]
    fn protected_profile_treats_missing_compiled_destructive_metadata_as_destructive() {
        let connection =
            connection_from_config("[profiles.p]\nuri = \"bolt://localhost\"\nprotected = true\n");
        let unknown = CompiledQuery::new(
            "MATCH (n:ZzFix540) DETACH DELETE n".to_string(),
            HashMap::new(),
        );
        let error = enforce_exec_governance(&connection, &compiled_input(unknown))
            .expect_err("missing destructive metadata must fail closed");
        assert_eq!(
            error.error_code,
            voyager_ogm::ErrorCode::DestructiveOperationBlocked
        );
    }

    #[test]
    fn output_target_must_be_a_regular_file_with_an_existing_parent() {
        let dir = test_temp_dir();
        let directory = dir.join("existing-dir");
        fs::create_dir(&directory).expect("create output directory");
        let error = match RowSink::new(Some(&directory)) {
            Ok(_) => panic!("a directory cannot be an output file"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
        assert!(error.to_string().contains("not a regular file"), "{error}");

        let missing_parent = dir.join("missing").join("out.json");
        let error = match RowSink::new(Some(&missing_parent)) {
            Ok(_) => panic!("a missing parent directory must fail before connecting"),
            Err(error) => error,
        };
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
        assert!(
            error.to_string().contains("not a usable output directory"),
            "{error}"
        );

        // If the target path is swapped to a directory after open, commit must fail cleanly.
        let swapped = dir.join("race.json");
        let mut writer = crate::output::open_atomic_file(&swapped).expect("open atomic writer");
        writer.write_all(b"{}\n").expect("write staged output");
        fs::create_dir(&swapped).expect("swap target to directory");
        let commit_err = writer
            .commit()
            .expect_err("commit must refuse a target swapped to a directory");
        assert_eq!(
            commit_err.kind(),
            io::ErrorKind::InvalidInput,
            "{commit_err}"
        );
        assert!(
            commit_err.to_string().contains("not a regular file"),
            "{commit_err}"
        );
        drop(writer);
        assert!(swapped.is_dir(), "existing directory must remain untouched");

        #[cfg(unix)]
        {
            let dangling = dir.join("dangling.json");
            std::os::unix::fs::symlink(dir.join("missing-target.json"), &dangling)
                .expect("create dangling symlink");
            let error = match RowSink::new(Some(&dangling)) {
                Ok(_) => panic!("a dangling symlink must fail before connecting"),
                Err(error) => error,
            };
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{error}");
            assert!(error.to_string().contains("dangling symlink"), "{error}");
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_only_profile_blocks_then_allows_a_compiled_statement() {
        let connection =
            connection_from_config("[profiles.p]\nuri = \"bolt://localhost\"\nread_only = true\n");
        let mut connection = connection;
        let error = enforce_compiled_governance(&connection, "exec", Some(&compiled_destructive()))
            .expect_err("read-only profile must block");
        assert_eq!(error.error_code, voyager_ogm::ErrorCode::ReadOnlyViolation);
        connection.read_only = false;
        connection.cfg.effective.read_only = false;
        let read_only = CompiledQuery::new("MATCH (n) RETURN n".to_string(), HashMap::new());
        enforce_compiled_governance(&connection, "exec", Some(&read_only))
            .expect("read-only query is allowed");
    }

    fn raw_input(statement: &str) -> ResolvedInput {
        ResolvedInput {
            statement: statement.to_string(),
            params: HashMap::new(),
            compiled: None,
        }
    }

    fn compiled_input(compiled: CompiledQuery) -> ResolvedInput {
        ResolvedInput {
            statement: compiled.statement.clone(),
            params: HashMap::new(),
            compiled: Some(compiled),
        }
    }

    #[test]
    fn protected_profile_refuses_raw_analyze_even_when_the_classifier_misses_a_write() {
        let connection =
            connection_from_config("[profiles.p]\nuri = \"bolt://localhost\"\nprotected = true\n");
        let input =
            raw_input("SELECT * FROM cypher('g', $$ CREATE (n:ZzExec494Hidden) $$) AS (v agtype)");
        let error = enforce_analyze_governance(&connection, "explain", &input, true)
            .expect_err("raw --analyze must fail closed on a protected profile");
        assert_eq!(
            error.error_code,
            voyager_ogm::ErrorCode::DestructiveOperationBlocked
        );

        let mut allowed = connection;
        allowed.cfg.effective.allow_destructive = true;
        enforce_analyze_governance(&allowed, "explain", &input, true)
            .expect("--allow-destructive lifts the protected block");
    }

    #[test]
    fn read_only_falkordb_refuses_raw_analyze() {
        let mut connection = connection_from_config(
            "[profiles.p]\nuri = \"falkordb://localhost\"\nread_only = true\n",
        );
        connection.parsed = ParsedUri::parse("falkordb://localhost").expect("URI");
        let error = enforce_analyze_governance(
            &connection,
            "explain",
            &raw_input("MATCH (n) RETURN n"),
            true,
        )
        .expect_err("FalkorDB PROFILE has no read-only mode");
        assert_eq!(error.error_code, voyager_ogm::ErrorCode::ReadOnlyViolation);
    }

    #[test]
    fn read_only_bolt_allows_read_only_raw_analyze_because_the_server_enforces_it() {
        let mut connection =
            connection_from_config("[profiles.p]\nuri = \"bolt://localhost\"\nread_only = true\n");
        connection.parsed = ParsedUri::parse("bolt://localhost").expect("URI");
        enforce_analyze_governance(
            &connection,
            "explain",
            &raw_input("MATCH (n) RETURN n"),
            true,
        )
        .expect("Bolt mode r backstops a read-only ANALYZE");
        let error =
            enforce_analyze_governance(&connection, "explain", &raw_input("CREATE (n)"), true)
                .expect_err("a recognized mutation stays refused");
        assert_eq!(error.error_code, voyager_ogm::ErrorCode::ReadOnlyViolation);
    }

    #[test]
    fn compiled_parameter_aware_governance_checks_bound_values() {
        let protected =
            connection_from_config("[profiles.p]\nuri = \"bolt://localhost\"\nprotected = true\n");

        let mut safe_compiled = CompiledQuery::new(
            "MATCH (n:Person) SET n.name = $__v0 RETURN n".to_string(),
            HashMap::from([(
                "__v0".to_string(),
                voyager_ogm::LiteralValue::String("alice".to_string()),
            )]),
        );
        safe_compiled.contains_mutation = Some(true);
        safe_compiled.contains_destructive_mutation = Some(false);
        let safe_params = HashMap::from([(
            "__v0".to_string(),
            ParamValue::Json(serde_json::json!("alice")),
        )]);
        enforce_compiled_governance_with_params(
            &protected,
            "exec",
            &safe_compiled,
            &safe_params,
            GovernanceTarget::CypherNeo4j,
            false,
        )
        .expect("non-null SET parameter is allowed under protected");

        let null_params = HashMap::from([(
            "__v0".to_string(),
            ParamValue::Json(serde_json::Value::Null),
        )]);
        let null_err = enforce_compiled_governance_with_params(
            &protected,
            "exec",
            &safe_compiled,
            &null_params,
            GovernanceTarget::CypherNeo4j,
            false,
        )
        .expect_err("null SET parameter must be blocked even with false destructive metadata");
        assert_eq!(
            null_err.error_code,
            voyager_ogm::ErrorCode::DestructiveOperationBlocked
        );

        let mut forged =
            CompiledQuery::new("MATCH (n) DETACH DELETE n".to_string(), HashMap::new());
        forged.contains_mutation = Some(false);
        forged.contains_destructive_mutation = Some(false);
        let forged_err = enforce_compiled_governance_with_params(
            &protected,
            "exec",
            &forged,
            &HashMap::new(),
            GovernanceTarget::CypherNeo4j,
            false,
        )
        .expect_err("forged compiled metadata cannot weaken lexical classification");
        assert_eq!(
            forged_err.error_code,
            voyager_ogm::ErrorCode::DestructiveOperationBlocked
        );
    }

    #[test]
    fn falkordb_read_only_analyze_enforces_compiled_read_classification() {
        let mut connection = connection_from_config(
            "[profiles.p]\nuri = \"falkordb://localhost\"\nread_only = true\n",
        );
        connection.parsed = ParsedUri::parse("falkordb://localhost").expect("URI");

        let mut valid_read = CompiledQuery::new("MATCH (n) RETURN n".to_string(), HashMap::new());
        valid_read.contains_mutation = Some(false);
        valid_read.contains_destructive_mutation = Some(false);
        enforce_analyze_governance(&connection, "explain", &compiled_input(valid_read), true)
            .expect("verified compiled read is allowed for FalkorDB analyze");

        let mut forged_write =
            CompiledQuery::new("CREATE (n) RETURN n".to_string(), HashMap::new());
        forged_write.contains_mutation = Some(false);
        forged_write.contains_destructive_mutation = Some(false);
        let forged_err =
            enforce_analyze_governance(&connection, "explain", &compiled_input(forged_write), true)
                .expect_err("forged write metadata must be refused on FalkorDB analyze");
        assert_eq!(
            forged_err.error_code,
            voyager_ogm::ErrorCode::ReadOnlyViolation
        );

        let unverified = CompiledQuery::new("MATCH (n) RETURN n".to_string(), HashMap::new());
        let unknown_err =
            enforce_analyze_governance(&connection, "explain", &compiled_input(unverified), true)
                .expect_err("missing mutation metadata must be refused on FalkorDB analyze");
        assert_eq!(
            unknown_err.error_code,
            voyager_ogm::ErrorCode::ReadOnlyViolation
        );
    }

    #[test]
    fn falkordb_bolt_explain_refusal_is_unsupported_feature() {
        let error = falkordb_bolt_explain_unsupported();
        assert_eq!(error.error_code, voyager_ogm::ErrorCode::UnsupportedFeature);
        assert_eq!(
            error.message,
            "FalkorDB over Bolt has no plan-only EXPLAIN; use the redis:// URI for GRAPH.EXPLAIN"
        );
        let falkordb = connection_from_config(
            "[profiles.p]\nuri = \"bolt://localhost\"\ndialect = \"falkordb\"\n",
        );
        assert!(explicit_falkordb_dialect(&falkordb));
        let cypher = connection_from_config(
            "[profiles.p]\nuri = \"bolt://localhost\"\ndialect = \"cypher\"\n",
        );
        assert!(!explicit_falkordb_dialect(&cypher));
        assert!(is_falkordb_server_info(
            &ServerInfo::new().with_product("FalkorDB")
        ));
        assert!(!is_falkordb_server_info(
            &ServerInfo::new().with_product("Neo4j")
        ));
    }

    #[test]
    fn post_connect_spec_engine_uses_detected_version_for_explicit_falkordb() {
        let union_spec = crate::parse_spec_input(
            r#"{"spec_version":1,"pipeline":[{"call_subquery":{"query":{"spec_version":1,"union_all":[{"spec_version":1,"projections":[["expr",["lit",1],"v"]]},{"spec_version":1,"projections":[["expr",["lit",2],"v"]]}]},"import":[],"in_transactions":false,"batch_size":null}},{"return":{"projections":[["expr",["ident","v"],null]]}}]}"#,
        )
        .expect("parse union spec");
        let redis = connection_from_config(
            "[profiles.p]\nuri = \"redis://localhost\"\ndialect = \"falkordb\"\n",
        );
        let falkor_info = ServerInfo::new()
            .with_product("FalkorDB")
            .with_version("8.10.2")
            .with_module_version("6.0.4");
        assert_eq!(
            resolve_post_connect_spec_engine(
                "exec",
                &redis,
                &union_spec,
                Some(EngineTarget::FalkorDb),
                None,
                PostConnectServerInfo::known(&falkor_info),
            )
            .expect("explicit falkordb on redis"),
            Some((EngineTarget::FalkorDb, Some("6.0.4".to_string())))
        );
        assert_eq!(
            resolve_post_connect_spec_engine(
                "exec",
                &redis,
                &union_spec,
                Some(EngineTarget::FalkorDb),
                Some("4.24.0"),
                PostConnectServerInfo::known(&falkor_info),
            )
            .expect("explicit falkordb with version"),
            None
        );
        let bolt = connection_from_config(
            "[profiles.p]\nuri = \"bolt://localhost\"\ndialect = \"falkordb\"\n",
        );
        let unknown_version = ServerInfo::new().with_product("FalkorDB");
        assert_eq!(
            resolve_post_connect_spec_engine(
                "exec",
                &bolt,
                &union_spec,
                Some(EngineTarget::FalkorDb),
                None,
                PostConnectServerInfo::known(&unknown_version),
            )
            .expect("explicit falkordb on bolt"),
            Some((EngineTarget::FalkorDb, None))
        );
        let neo4j_info = ServerInfo::new()
            .with_product("Neo4j")
            .with_version("5.26.0");
        assert_eq!(
            resolve_post_connect_spec_engine(
                "exec",
                &bolt,
                &union_spec,
                Some(EngineTarget::FalkorDb),
                None,
                PostConnectServerInfo::known(&neo4j_info),
            )
            .expect("explicit falkordb over neo4j info"),
            Some((EngineTarget::FalkorDb, None))
        );
        assert_eq!(
            resolve_post_connect_spec_engine(
                "exec",
                &bolt,
                &union_spec,
                None,
                None,
                PostConnectServerInfo::known(&neo4j_info),
            )
            .expect("known neo4j product"),
            None
        );
        let cypher_bolt = connection_from_config(
            "[profiles.p]\nuri = \"bolt://localhost\"\ndialect = \"cypher\"\n",
        );
        let missing_product = ServerInfo::default();
        let err = resolve_post_connect_spec_engine(
            "exec",
            &cypher_bolt,
            &union_spec,
            None,
            None,
            PostConnectServerInfo::known(&missing_product),
        )
        .expect_err("unknown Bolt product must fail closed on guarded spec");
        assert_eq!(err.error_code, voyager_ogm::ErrorCode::UnsupportedFeature);
        assert_eq!(
            err.context.get("reason").and_then(Value::as_str),
            Some("product_unknown")
        );
    }

    #[test]
    fn compiled_analyze_governance_treats_unknown_mutation_as_mutating() {
        let connection =
            connection_from_config("[profiles.p]\nuri = \"bolt://localhost\"\nread_only = true\n");
        let unknown = compiled_input(CompiledQuery::new(
            "MATCH (n) RETURN n".to_string(),
            HashMap::new(),
        ));
        let error = enforce_analyze_governance(&connection, "explain", &unknown, true)
            .expect_err("unknown mutation metadata must fail closed");
        assert_eq!(error.error_code, voyager_ogm::ErrorCode::ReadOnlyViolation);

        let mut read_only = CompiledQuery::new("MATCH (n) RETURN n".to_string(), HashMap::new());
        read_only.contains_mutation = Some(false);
        read_only.contains_destructive_mutation = Some(false);
        enforce_analyze_governance(&connection, "explain", &compiled_input(read_only), true)
            .expect("verified non-mutating compiled input is allowed");
    }

    #[test]
    fn empty_and_malformed_input_documents_use_documented_codes() {
        let dir = test_temp_dir();
        let empty = dir.join("empty.json");
        let malformed = dir.join("malformed.json");
        fs::write(&empty, "\n  \n").expect("empty");
        fs::write(&malformed, "not json").expect("malformed");
        let cfg = connection_from_config("[profiles.p]\nuri = \"bolt://localhost\"\n").cfg;
        let out = test_output();
        let input = |spec: Option<&Path>, compiled: Option<&Path>| QueryInputArgs {
            query: None,
            file: None,
            spec: spec.map(|path| path.to_string_lossy().into_owned()),
            compiled: compiled.map(|path| path.to_string_lossy().into_owned()),
            params: None,
            params_file: None,
        };

        let error =
            resolve_input("exec", &input(Some(&empty), None), &cfg, &out).expect_err("empty spec");
        assert_eq!(error.exit_code(), EXIT_USAGE);
        let error = resolve_input("exec", &input(None, Some(&empty)), &cfg, &out)
            .expect_err("empty compiled");
        assert_eq!(error.exit_code(), EXIT_USAGE);
        let error = resolve_input("exec", &input(None, Some(&malformed)), &cfg, &out)
            .expect_err("malformed compiled");
        assert_eq!(error.exit_code(), EXIT_DATA_OR_CHECK);
        let _ = fs::remove_dir_all(&dir);
    }

    fn parse_exec(args: &[&str]) -> Result<crate::Commands, clap::Error> {
        use clap::Parser as _;
        crate::Cli::try_parse_from(std::iter::once("voyager").chain(args.iter().copied()))
            .map(|cli| cli.command)
    }

    #[test]
    fn parses_each_exec_input_mode() {
        match parse_exec(&["exec", "--uri", "bolt://localhost", "RETURN 1"]).unwrap() {
            crate::Commands::Exec(args) => {
                assert_eq!(args.input.query.as_deref(), Some("RETURN 1"));
            }
            other => panic!("expected exec, got {other:?}"),
        }
        match parse_exec(&[
            "exec",
            "--uri",
            "bolt://localhost",
            "--file",
            "q.cypher",
            "--params",
            "{\"x\":1}",
        ])
        .unwrap()
        {
            crate::Commands::Exec(args) => {
                assert_eq!(args.input.file.as_deref(), Some("q.cypher"));
                assert_eq!(args.input.params.as_deref(), Some("{\"x\":1}"));
            }
            other => panic!("expected exec, got {other:?}"),
        }
        match parse_exec(&["exec", "--uri", "bolt://localhost", "--spec", "q.json"]).unwrap() {
            crate::Commands::Exec(args) => {
                assert_eq!(args.input.spec.as_deref(), Some("q.json"));
            }
            other => panic!("expected exec, got {other:?}"),
        }
        match parse_exec(&[
            "exec",
            "--uri",
            "bolt://localhost",
            "--spec",
            "q.json",
            "--params",
            "{\"p\":1}",
        ])
        .unwrap()
        {
            crate::Commands::Exec(args) => {
                assert_eq!(args.input.spec.as_deref(), Some("q.json"));
                assert_eq!(args.input.params.as_deref(), Some("{\"p\":1}"));
            }
            other => panic!("expected exec, got {other:?}"),
        }
        match parse_exec(&["exec", "--uri", "bolt://localhost", "--compiled", "-"]).unwrap() {
            crate::Commands::Exec(args) => {
                assert_eq!(args.input.compiled.as_deref(), Some("-"));
            }
            other => panic!("expected exec, got {other:?}"),
        }
        // A project default profile or VOYAGER_PROFILE alone must satisfy clap;
        // the connection resolver reports a missing URI after config loads.
        match parse_exec(&["exec", "RETURN 1"]).unwrap() {
            crate::Commands::Exec(args) => {
                assert_eq!(args.connection.uri, None);
                assert_eq!(args.input.query.as_deref(), Some("RETURN 1"));
            }
            other => panic!("expected exec, got {other:?}"),
        }
    }

    #[test]
    fn ambiguous_or_empty_exec_invocations_are_usage_errors() {
        for args in [
            vec!["exec", "--uri", "bolt://localhost"],
            vec![
                "exec",
                "--uri",
                "bolt://localhost",
                "RETURN 1",
                "--file",
                "q",
            ],
            vec![
                "exec",
                "--uri",
                "bolt://localhost",
                "--spec",
                "a.json",
                "--compiled",
                "b.json",
            ],
            vec![
                "exec",
                "--uri",
                "bolt://localhost",
                "--spec",
                "a.json",
                "--params",
                "{}",
                "--params-file",
                "p.json",
            ],
            vec!["exec", "--uri", "bolt://localhost", "--all", "--limit", "5"],
        ] {
            assert!(parse_exec(&args).is_err(), "{args:?} must be rejected");
        }
    }

    #[test]
    fn parses_explain_analyze_and_formats() {
        match parse_exec(&[
            "explain",
            "--uri",
            "bolt://localhost",
            "--analyze",
            "-f",
            "json",
            "RETURN 1",
        ])
        .unwrap()
        {
            crate::Commands::Explain(args) => {
                assert!(args.analyze);
                assert_eq!(args.format, Some(QueryFormat::Json));
            }
            other => panic!("expected explain, got {other:?}"),
        }
    }

    fn test_temp_dir() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "voyager-exec-unit-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.subsec_nanos())
                .unwrap_or_default()
        ));
        fs::create_dir_all(&path).expect("temp dir");
        path
    }

    fn test_output() -> OutputWriter {
        use crate::output::{ColorChoice, OutputSettings};
        OutputWriter::new(OutputSettings::resolve(
            OutputFormat::Text,
            ColorChoice::Never,
            true,
            false,
            true,
            Some(false),
        ))
    }

    fn sample_stream(
        columns: Vec<&str>,
        rows: Vec<Vec<voyager_drivers::ResultValue>>,
    ) -> ResultStream<Box<dyn AsyncConnection>> {
        let result = voyager_drivers::QueryResult::from_rows(
            columns.into_iter().map(str::to_string).collect(),
            rows,
            Vec::new(),
            voyager_drivers::QuerySummary::empty(),
        );
        ResultStream::from_buffered(voyager_drivers::BufferedStreamCursor::from_query_result(
            result, 1,
        ))
    }

    fn sample_stream_with_hints(
        columns: Vec<&str>,
        rows: Vec<Vec<voyager_drivers::ResultValue>>,
        hints: Vec<ColumnHint>,
    ) -> ResultStream<Box<dyn AsyncConnection>> {
        let result = voyager_drivers::QueryResult::from_rows(
            columns.into_iter().map(str::to_string).collect(),
            rows,
            hints,
            voyager_drivers::QuerySummary::empty(),
        );
        ResultStream::from_buffered(voyager_drivers::BufferedStreamCursor::from_query_result(
            result, 1,
        ))
    }

    #[tokio::test]
    async fn json_output_marks_truncated_and_closes_arrays() {
        let dir = test_temp_dir();
        let path = dir.join("out.json");
        let out = test_output();
        let mut stream = sample_stream(
            vec!["x"],
            vec![
                vec![voyager_drivers::ResultValue::Int(1)],
                vec![voyager_drivers::ResultValue::Int(2)],
                vec![voyager_drivers::ResultValue::Int(3)],
            ],
        );
        write_rows(
            &mut stream,
            QueryFormat::Json,
            Some(2),
            "TEST",
            &out,
            &mut { RowSink::new(Some(&path)).expect("sink") },
        )
        .await
        .expect("write JSON");
        let text = fs::read_to_string(&path).expect("read JSON");
        let payload: Value = serde_json::from_str(&text).expect("parse JSON");
        assert_eq!(payload["row_count"], 2);
        assert_eq!(payload["truncated"], true);
        assert_eq!(payload["rows"][0]["x"], 1);
        assert!(payload["warnings"].is_array());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "no temp file");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn jsonl_output_warns_once_when_truncated() {
        let dir = test_temp_dir();
        let path = dir.join("out.jsonl");
        let out = test_output();
        let mut stream = sample_stream(
            vec!["x"],
            vec![
                vec![voyager_drivers::ResultValue::Int(1)],
                vec![voyager_drivers::ResultValue::Int(2)],
                vec![voyager_drivers::ResultValue::Int(3)],
            ],
        );
        write_rows(
            &mut stream,
            QueryFormat::Jsonl,
            Some(2),
            "TEST",
            &out,
            &mut { RowSink::new(Some(&path)).expect("sink") },
        )
        .await
        .expect("write JSONL");
        let text = fs::read_to_string(&path).expect("read JSONL");
        assert_eq!(text.lines().count(), 2);
        let warnings = out.warning_values();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0]["code"], "ROW_LIMIT_REACHED");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn csv_output_escapes_values_and_writes_a_header() {
        let dir = test_temp_dir();
        let path = dir.join("out.csv");
        let out = test_output();
        let mut stream = sample_stream(
            vec!["name", "note"],
            vec![vec![
                voyager_drivers::ResultValue::Str("a,b".into()),
                voyager_drivers::ResultValue::Str("say \"hi\"".into()),
            ]],
        );
        write_rows(&mut stream, QueryFormat::Csv, None, "TEST", &out, &mut {
            RowSink::new(Some(&path)).expect("sink")
        })
        .await
        .expect("write CSV");
        let text = fs::read_to_string(&path).expect("read CSV");
        assert_eq!(text, "name,note\n\"a,b\",\"say \"\"hi\"\"\"\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn json_output_column_types_are_last_key_after_rows() {
        use voyager_drivers::ResultValue;
        use voyager_drivers::value::ResultMap;
        let dir = test_temp_dir();
        let path = dir.join("out.json");
        let out = test_output();
        let mut stream = sample_stream(
            vec![
                "id", "score", "name", "active", "tags", "labels", "attrs", "missing",
            ],
            vec![
                vec![
                    ResultValue::Int(1),
                    ResultValue::Float(1.5),
                    ResultValue::Str("ada".into()),
                    ResultValue::Bool(true),
                    ResultValue::List(vec![ResultValue::Int(1), ResultValue::Int(2)].into()),
                    ResultValue::List(
                        vec![ResultValue::Str("a".into()), ResultValue::Int(1)].into(),
                    ),
                    ResultValue::Map(ResultMap::from_entries(vec![(
                        "k".into(),
                        ResultValue::Int(1),
                    )])),
                    ResultValue::Null,
                ],
                vec![
                    ResultValue::Int(2),
                    ResultValue::Float(2.5),
                    ResultValue::Str("bob".into()),
                    ResultValue::Bool(false),
                    ResultValue::List(vec![ResultValue::Int(3)].into()),
                    ResultValue::List(
                        vec![ResultValue::Str("b".into()), ResultValue::Int(2)].into(),
                    ),
                    ResultValue::Map(ResultMap::new()),
                    ResultValue::Null,
                ],
            ],
        );
        write_rows(&mut stream, QueryFormat::Json, None, "TEST", &out, &mut {
            RowSink::new(Some(&path)).expect("sink")
        })
        .await
        .expect("write JSON");
        let text = fs::read_to_string(&path).expect("read JSON");
        let payload: Value = serde_json::from_str(&text).expect("parse JSON");
        assert_eq!(
            payload["column_types"],
            json!([
                "int",
                "float",
                "str",
                "bool",
                "list<int>",
                "list",
                "map",
                "unknown"
            ]),
            "{text}"
        );
        let columns_at = text.find("\"columns\":").expect("columns key");
        let rows_at = text.find("\"rows\":").expect("rows key");
        let warnings_at = text.find("\"warnings\":").expect("warnings key");
        let types_at = text.find("\"column_types\":").expect("column_types key");
        assert!(
            columns_at < rows_at && rows_at < warnings_at && warnings_at < types_at,
            "column_types must be the last key after rows and warnings: {text}"
        );
        assert!(
            text[types_at..].ends_with("]}\n"),
            "column_types must be the final field before the closing brace: {text}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn json_column_types_cover_mixed_and_all_null_columns() {
        use voyager_drivers::ResultValue;
        let dir = test_temp_dir();
        let path = dir.join("out.json");
        let out = test_output();
        let mut stream = sample_stream(
            vec![
                "mixed_two",
                "mixed_many",
                "nulls",
                "list_int",
                "list_hetero",
            ],
            vec![
                vec![
                    ResultValue::Int(1),
                    ResultValue::Int(1),
                    ResultValue::Null,
                    ResultValue::List(vec![ResultValue::Int(1), ResultValue::Int(2)].into()),
                    ResultValue::List(
                        vec![ResultValue::Int(1), ResultValue::Str("x".into())].into(),
                    ),
                ],
                vec![
                    ResultValue::Str("x".into()),
                    ResultValue::Str("x".into()),
                    ResultValue::Null,
                    ResultValue::List(vec![ResultValue::Int(3)].into()),
                    ResultValue::List(
                        vec![ResultValue::Str("y".into()), ResultValue::Int(2)].into(),
                    ),
                ],
                vec![
                    ResultValue::Int(2),
                    ResultValue::Bool(true),
                    ResultValue::Null,
                    ResultValue::Null,
                    ResultValue::Null,
                ],
            ],
        );
        write_rows(&mut stream, QueryFormat::Json, None, "TEST", &out, &mut {
            RowSink::new(Some(&path)).expect("sink")
        })
        .await
        .expect("write JSON");
        let payload: Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("read JSON")).expect("parse");
        assert_eq!(
            payload["column_types"],
            json!(["int|str", "mixed", "unknown", "list<int>", "list"])
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn json_column_types_use_metadata_hints_on_empty_results() {
        use voyager_drivers::value::arrow::EmptyColumnKind;
        let dir = test_temp_dir();
        let path = dir.join("out.json");
        let out = test_output();
        let mut stream = sample_stream_with_hints(
            vec!["id", "name", "tags", "auto", "age"],
            Vec::new(),
            vec![
                ColumnHint::PgEmptyTyped(EmptyColumnKind::Int),
                ColumnHint::PgEmptyTyped(EmptyColumnKind::Str),
                ColumnHint::PgArray {
                    depth: 1,
                    elem_hint: Box::new(ColumnHint::PgEmptyTyped(EmptyColumnKind::Int)),
                },
                ColumnHint::Auto,
                ColumnHint::Age,
            ],
        );
        write_rows(&mut stream, QueryFormat::Json, None, "TEST", &out, &mut {
            RowSink::new(Some(&path)).expect("sink")
        })
        .await
        .expect("write JSON");
        let payload: Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("read JSON")).expect("parse");
        assert_eq!(
            payload["column_types"],
            json!(["int", "str", "list<int>", "unknown", "agtype"])
        );
        assert_eq!(payload["row_count"], 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "shell")]
    #[test]
    fn shell_json_output_stays_without_column_types() {
        use voyager_drivers::ResultValue;
        let out = test_output();
        let columns = vec!["x".to_string()];
        let rows = vec![vec![ResultValue::Int(1)]];
        let rendered = render_buffered_rows(&columns, &rows, QueryFormat::Json, None, &out);
        assert_eq!(
            rendered.text,
            "{\"columns\":[\"x\"],\"rows\":[{\"x\":1}],\"row_count\":1,\"truncated\":false,\"warnings\":[]}\n"
        );
    }

    #[tokio::test]
    async fn duplicate_json_columns_are_disambiguated_with_a_warning() {
        let dir = test_temp_dir();
        let path = dir.join("out.json");
        let out = test_output();
        let mut stream = sample_stream(
            vec!["x", "x"],
            vec![vec![
                voyager_drivers::ResultValue::Int(1),
                voyager_drivers::ResultValue::Int(2),
            ]],
        );
        write_rows(&mut stream, QueryFormat::Json, None, "TEST", &out, &mut {
            RowSink::new(Some(&path)).expect("sink")
        })
        .await
        .expect("write JSON");
        let payload: Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("read JSON")).expect("parse");
        assert_eq!(payload["columns"], json!(["x", "x_2"]));
        assert_eq!(payload["rows"][0]["x"], 1);
        assert_eq!(payload["rows"][0]["x_2"], 2);
        assert!(
            payload["warnings"]
                .as_array()
                .is_some_and(|warnings| warnings.iter().any(|warning| warning["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("duplicate column")))),
            "{payload}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn exact_cap_that_drops_nothing_is_not_marked_truncated() {
        let dir = test_temp_dir();
        let path = dir.join("out.json");
        let out = test_output();
        let mut stream = sample_stream(
            vec!["x"],
            vec![
                vec![voyager_drivers::ResultValue::Int(1)],
                vec![voyager_drivers::ResultValue::Int(2)],
            ],
        );
        write_rows(
            &mut stream,
            QueryFormat::Json,
            Some(2),
            "TEST",
            &out,
            &mut { RowSink::new(Some(&path)).expect("sink") },
        )
        .await
        .expect("write JSON");
        let payload: Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("read JSON")).expect("parse");
        assert_eq!(payload["row_count"], 2);
        assert_eq!(payload["truncated"], false, "{payload}");
        assert!(
            !out.warning_values()
                .iter()
                .any(|warning| warning["code"] == "ROW_LIMIT_REACHED"),
            "exact cap must not warn"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn table_output_warns_when_the_cap_drops_rows() {
        let dir = test_temp_dir();
        let path = dir.join("out.txt");
        let out = test_output();
        let mut stream = sample_stream(
            vec!["x"],
            vec![
                vec![voyager_drivers::ResultValue::Int(1)],
                vec![voyager_drivers::ResultValue::Int(2)],
                vec![voyager_drivers::ResultValue::Int(3)],
            ],
        );
        write_rows(
            &mut stream,
            QueryFormat::Table,
            Some(2),
            "TEST",
            &out,
            &mut { RowSink::new(Some(&path)).expect("sink") },
        )
        .await
        .expect("write table");
        let warnings = out.warning_values();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(warnings[0]["code"], "ROW_LIMIT_REACHED");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn table_output_escapes_terminal_control_characters() {
        let out = test_output();
        let headers = ["h\u{1b}]0;title\u{7}"];
        let rows = vec![
            vec!["\u{1b}]52;c;YQ==\u{7}".to_string()],
            vec!["\u{1b}[31mRED\u{1b}[0m".to_string()],
            vec!["\u{9b}31mC1\u{9b}0m".to_string()],
        ];
        for text in [
            out.render_table(&headers, &rows),
            out.render_table_plain(&headers, &rows),
        ] {
            assert!(!text.contains('\u{1b}'), "raw escape: {text:?}");
            assert!(!text.contains('\u{7}'), "raw bell: {text:?}");
            assert!(!text.contains('\u{9b}'), "raw C1 CSI: {text:?}");
            assert!(text.contains("\\u{1b}"), "{text:?}");
            assert!(text.contains("\\u{7}"), "{text:?}");
            assert!(text.contains("\\u{9b}"), "{text:?}");
        }
    }

    #[tokio::test]
    async fn file_table_output_is_plain_without_ansi_even_on_a_tty() {
        let dir = test_temp_dir();
        let path = dir.join("out.txt");
        let mut settings = crate::output::OutputSettings::resolve(
            OutputFormat::Text,
            crate::output::ColorChoice::Always,
            true,
            false,
            true,
            Some(true),
        );
        settings.stdout_tty = true;
        settings.stdout_color = true;
        let out = OutputWriter::new(settings);
        let mut stream = sample_stream(vec!["x"], vec![vec![voyager_drivers::ResultValue::Int(1)]]);
        write_rows(&mut stream, QueryFormat::Table, None, "TEST", &out, &mut {
            RowSink::new(Some(&path)).expect("sink")
        })
        .await
        .expect("write table");
        let text = fs::read_to_string(&path).expect("read table");
        assert!(!text.contains('\u{1b}'), "ANSI in file: {text:?}");
        assert!(!text.contains('┌'), "Unicode box drawing in file: {text:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn atomic_output_preserves_permissions_and_refuses_read_only_targets() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = test_temp_dir();
        let path = dir.join("out.json");
        fs::write(&path, "old").expect("write old");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).expect("chmod");
        {
            let mut sink = RowSink::new(Some(&path)).expect("sink");
            sink.write_all(b"new").expect("write");
            sink.commit().expect("commit");
        }
        assert_eq!(fs::read_to_string(&path).expect("read"), "new");
        assert_eq!(
            fs::metadata(&path).expect("metadata").permissions().mode() & 0o777,
            0o600
        );

        fs::set_permissions(&path, fs::Permissions::from_mode(0o400)).expect("readonly");
        assert!(
            RowSink::new(Some(&path)).is_err(),
            "read-only target accepted"
        );
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn dropping_an_uncommitted_sink_leaves_the_target_untouched() {
        let dir = test_temp_dir();
        let path = dir.join("out.txt");
        fs::write(&path, "previous").expect("write previous");
        {
            let mut sink = RowSink::new(Some(&path)).expect("sink");
            sink.write_all(b"partial").expect("write partial");
        }
        assert_eq!(fs::read_to_string(&path).expect("read"), "previous");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "temp file leaked");
        let _ = fs::remove_dir_all(&dir);
    }

    fn non_finite_row() -> Vec<voyager_drivers::ResultValue> {
        use voyager_drivers::ResultValue;
        vec![
            ResultValue::Float(f64::NAN),
            ResultValue::List(
                vec![ResultValue::Float(f64::INFINITY), ResultValue::Int(1)].into_boxed_slice(),
            ),
            ResultValue::Map(voyager_drivers::value::ResultMap::from_entries(vec![(
                "ninf".into(),
                ResultValue::Float(f64::NEG_INFINITY),
            )])),
        ]
    }

    #[test]
    fn json_rows_tag_non_finite_floats_at_every_depth() {
        let object = row_object(&["nan".into(), "xs".into(), "m".into()], &non_finite_row());
        assert_eq!(
            object,
            json!({
                "nan": {"$voyager_float": "NaN"},
                "xs": [{"$voyager_float": "Infinity"}, 1],
                "m": {"ninf": {"$voyager_float": "-Infinity"}}
            })
        );
    }

    #[tokio::test]
    async fn non_finite_floats_render_in_every_output_format() {
        let dir = test_temp_dir();
        let out = test_output();
        let columns = ["nan".to_string(), "xs".to_string(), "m".to_string()];
        for (format, file) in [
            (QueryFormat::Json, "out.json"),
            (QueryFormat::Jsonl, "out.jsonl"),
            (QueryFormat::Csv, "out.csv"),
            (QueryFormat::Table, "out.txt"),
        ] {
            let path = dir.join(file);
            let mut stream = sample_stream(
                columns.iter().map(String::as_str).collect(),
                vec![non_finite_row()],
            );
            write_rows(&mut stream, format, None, "TEST", &out, &mut {
                RowSink::new(Some(&path)).expect("sink")
            })
            .await
            .expect("write output");
            let text = fs::read_to_string(&path).expect("read output");
            match format {
                QueryFormat::Json => {
                    let payload: Value = serde_json::from_str(&text).expect("JSON");
                    assert_eq!(payload["rows"][0]["nan"], json!({"$voyager_float": "NaN"}));
                    assert_eq!(
                        payload["rows"][0]["xs"][0],
                        json!({"$voyager_float": "Infinity"})
                    );
                    assert_eq!(
                        payload["rows"][0]["m"]["ninf"],
                        json!({"$voyager_float": "-Infinity"})
                    );
                }
                QueryFormat::Jsonl => {
                    let payload: Value = serde_json::from_str(text.trim()).expect("JSONL row");
                    assert_eq!(payload["nan"], json!({"$voyager_float": "NaN"}));
                    assert_eq!(payload["xs"][0], json!({"$voyager_float": "Infinity"}));
                }
                QueryFormat::Csv => {
                    assert!(text.contains("NaN"), "{text}");
                    assert!(text.contains("[Infinity,1]"), "{text}");
                    assert!(text.contains("ninf"), "{text}");
                    assert!(text.contains("-Infinity"), "{text}");
                    assert!(!text.contains("null"), "{text}");
                }
                QueryFormat::Table => {
                    assert!(text.contains("NaN"), "{text}");
                    assert!(text.contains("Infinity"), "{text}");
                    assert!(!text.contains("null"), "{text}");
                }
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn csv_neutralises_formula_text_but_keeps_numeric_signs() {
        use voyager_drivers::ResultValue;
        for text in ["=cmd", "+1", "-x", "@x", "\t=1", "\r=1"] {
            assert_eq!(
                csv_cell(&ResultValue::Str(text.into())),
                format!("'{text}"),
                "{text:?}"
            );
        }
        assert_eq!(csv_cell(&ResultValue::Str("plain".into())), "plain");
        assert_eq!(csv_cell(&ResultValue::Int(-5)), "-5");
        assert_eq!(csv_cell(&ResultValue::Float(-5.0)), "-5.0");
    }

    #[test]
    fn iso_years_use_expanded_or_four_digit_forms() {
        use voyager_drivers::ResultValue;
        use voyager_drivers::value::ymd_to_days;
        for (year, month, day, expected) in [
            (-1, 1, 1, "-0001-01-01"),
            (0, 1, 1, "0000-01-01"),
            (1, 1, 1, "0001-01-01"),
            (9999, 12, 31, "9999-12-31"),
        ] {
            assert_eq!(
                cell_text(&ResultValue::Date(ymd_to_days(year, month, day)), ""),
                expected,
                "{year}"
            );
        }
        assert_eq!(
            cell_text(
                &ResultValue::LocalDateTime {
                    seconds: ymd_to_days(0, 1, 1) * 86_400,
                    nanoseconds: 0,
                },
                ""
            ),
            "0000-01-01T00:00:00"
        );
    }

    #[test]
    fn compiled_non_finite_parameter_sentinels_are_restored() {
        let text = r#"{"statement":" RETURN $p AS v","parameters":{"p":{"$voyager_float":"NaN"}},"contains_mutation":false,"contains_destructive_mutation":false}"#;
        let compiled = parse_compiled_input(text).expect("parse compiled input");
        assert!(
            matches!(compiled.parameters.get("p"), Some(LiteralValue::Float64(value)) if value.is_nan()),
            "{:?}",
            compiled.parameters
        );
        assert!(matches!(
            json_to_literal(&json!({"$voyager_float": "-Infinity"})),
            LiteralValue::Float64(value) if value == f64::NEG_INFINITY
        ));
    }

    #[test]
    fn user_parameters_merge_over_literals_but_cannot_overwrite_generated_names() {
        for reserved in ["__v0", "__V0", "__v_name"] {
            let mut params = HashMap::new();
            let error = merge_user_params(
                "exec",
                &mut params,
                HashMap::from([(reserved.to_string(), ParamValue::Json(json!(9)))]),
            )
            .expect_err("reserved parameter name must be refused");
            assert_eq!(error.error_code, voyager_ogm::ErrorCode::InvalidInput);
            assert_eq!(error.exit_code(), EXIT_USAGE);
        }

        let mut params = HashMap::new();
        merge_user_params(
            "exec",
            &mut params,
            HashMap::from([("p".to_string(), ParamValue::Json(json!(7)))]),
        )
        .expect("ordinary parameter may be merged");
        assert_eq!(params.get("p"), Some(&ParamValue::Json(json!(7))));
    }

    #[test]
    fn explain_plan_is_always_an_array() {
        assert_eq!(
            normalize_plan(json!({"Plan": {"Node Type": "Result"}})),
            json!([{"Plan": {"Node Type": "Result"}}])
        );
        assert_eq!(normalize_plan(json!([" * Produce"])), json!([" * Produce"]));
        assert_eq!(
            normalize_plan(json!("GRAPH.EXPLAIN text")),
            json!(["GRAPH.EXPLAIN text"])
        );
        assert_eq!(normalize_plan(Value::Null), json!([]));
    }

    #[test]
    fn exec_retries_only_a_connect_handshake_timeout() {
        let handshake = voyager_drivers::NetError::Timeout(
            "Connection or handshake to Bolt server at host:7689 timed out after 10s".to_string(),
        );
        assert!(is_connect_handshake_timeout(&handshake));
        let query =
            voyager_drivers::NetError::Timeout("Query execution timed out after 10s".to_string());
        assert!(!is_connect_handshake_timeout(&query));
        let stream =
            voyager_drivers::NetError::Timeout("Opening stream timed out after 10s".to_string());
        assert!(!is_connect_handshake_timeout(&stream));
        let other = voyager_drivers::NetError::ConnectionFailed(
            "Connection or handshake failed".to_string(),
        );
        assert!(!is_connect_handshake_timeout(&other));
    }

    #[test]
    fn exec_engine_label_uses_the_stream_server_product() {
        let falkordb = ServerInfo::new().with_product("FalkorDB");
        assert_eq!(
            engine_product(DatabaseProtocol::Bolt, false, Some(&falkordb)),
            "falkordb"
        );
        let neo4j = ServerInfo::new().with_product("Neo4j");
        assert_eq!(
            engine_product(DatabaseProtocol::Bolt, false, Some(&neo4j)),
            "neo4j"
        );
        let unknown = ServerInfo::new().with_product("SomeDB");
        assert_eq!(
            engine_product(DatabaseProtocol::Bolt, false, Some(&unknown)),
            "neo4j"
        );
    }

    #[test]
    fn explain_tx_control_has_expected_verdicts() {
        let cases: &[(&str, usize, bool)] = &[
            // Basic transaction-control statements and case variants
            ("BEGIN", 1, true),
            ("begin;", 1, true),
            ("BeGiN WORK", 1, true),
            ("BEGIN TRANSACTION ISOLATION LEVEL SERIALIZABLE", 1, true),
            ("START TRANSACTION", 1, true),
            ("start transaction read only", 1, true),
            ("START", 1, true),
            ("COMMIT", 1, true),
            ("commit and chain", 1, true),
            ("END", 1, true),
            ("END WORK", 1, true),
            ("ABORT", 1, true),
            ("ROLLBACK", 1, true),
            ("rollback to savepoint sp1", 1, true),
            ("SAVEPOINT sp1", 1, true),
            ("RELEASE SAVEPOINT sp1", 1, true),
            ("RELEASE sp1", 1, true),
            ("SET TRANSACTION ISOLATION LEVEL READ COMMITTED", 1, true),
            ("set transaction read only", 1, true),
            ("PREPARE TRANSACTION 'tx1'", 1, true),
            ("prepare transaction 't1'", 1, true),
            // Non-transaction-control SET / PREPARE / similar identifiers
            ("SET statement_timeout = 100", 1, false),
            ("SET LOCAL lock_timeout = '1s'", 1, false),
            ("PREPARE p1 AS SELECT 1", 1, false),
            ("BEGIN_TX", 1, false),
            ("COMMITMENT", 1, false),
            ("SET $TRANSACTION", 1, false),
            ("SET 0TRANSACTION", 1, false),
            ("$BEGIN", 1, false),
            ("$1 BEGIN", 1, false),
            ("0x1f BEGIN", 1, false),
            ("SELECT 1", 1, false),
            // Comments before, between, and after tokens
            ("-- leading comment\nBEGIN", 1, true),
            ("-- cr comment\rBEGIN", 1, true),
            ("// slash-slash is not a SQL comment\nBEGIN", 1, false),
            ("/* block */ COMMIT", 1, true),
            ("/* outer /* inner; */ still comment */ ROLLBACK", 1, true),
            ("SET /* mid */ TRANSACTION READ ONLY", 1, true),
            ("/* BEGIN */ SELECT 1", 1, false),
            ("-- COMMIT\nSELECT 1", 1, false),
            ("-- only a comment", 0, false),
            ("/* nested /* comment */ */", 0, false),
            // Quoting and literals
            ("\"BEGIN\"", 1, false),
            ("\"SET\" TRANSACTION", 1, false),
            ("SET \"TRANSACTION\"", 1, false),
            ("'BEGIN'", 1, false),
            ("$$BEGIN$$", 1, false),
            ("$tag$COMMIT; ROLLBACK$tag$", 1, false),
            ("SELECT 'a; BEGIN';", 1, false),
            ("SELECT E'\\\\'; BEGIN", 2, true),
            ("SELECT E'a''b; COMMIT'; SELECT 2", 2, false),
            ("SELECT U&'a\\'; ROLLBACK", 2, true),
            // Whitespace (ASCII and Unicode)
            ("   \t\r\n\x0b\x0c  BEGIN  \x0b", 1, true),
            ("SET\x0bTRANSACTION\x0cREAD ONLY", 1, true),
            ("\u{00A0}BEGIN", 1, false),
            ("\u{FEFF}BEGIN", 1, false),
            ("BEGIN\u{00A0}", 1, false),
            ("\u{3000}COMMIT", 1, false),
            ("SET\u{00A0}TRANSACTION", 1, false),
            // Multi-statement and empty/semicolon edge cases
            ("", 0, false),
            ("   ;  ;; ", 0, false),
            ("; BEGIN ;", 1, true),
            ("SELECT 1; BEGIN", 2, true),
            ("SELECT 1;; COMMIT", 2, true),
            ("SELECT 1; /* comment */", 1, false),
            // EXPLAIN forms
            ("EXPLAIN SELECT 1", 1, false),
            ("EXPLAIN ANALYZE SELECT 1", 1, false),
            ("EXPLAIN (ANALYZE, FORMAT JSON) SELECT 1", 1, false),
            ("EXPLAIN BEGIN", 1, false),
            ("EXPLAIN (FORMAT JSON) COMMIT", 1, false),
            ("EXPLAIN SELECT 1; BEGIN", 2, true),
            // Unterminated constructs (fail-open parity with legacy scan_sql_statements)
            ("SELECT 'unterminated", 1, false),
            ("BEGIN 'unterminated", 1, true),
        ];

        for &(sql, expected_count, expected_tx) in cases {
            let scan = scan_explain_sql(sql);
            assert_eq!(
                scan.statement_count, expected_count,
                "unexpected statement_count for {sql:?}"
            );
            assert_eq!(
                scan.has_tx_control, expected_tx,
                "unexpected has_tx_control for {sql:?}"
            );
        }
    }
}
