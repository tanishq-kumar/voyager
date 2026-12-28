//! `voyager migrate` CLI subcommands and output formatting.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use serde_json::{Value, json};
use voyager_drivers::migrations::{
    DriftOptions, MigrationApplyResult, MigrationRunOptions, MigrationStatus,
    clear_migration_progress, describe_error, downgrade, drift_report,
    force_release_migration_lock, plan as live_plan, resolve_migration_target_identity, status,
    upgrade,
};
use voyager_drivers::{DatabaseProtocol, NetError, ParsedUri};
use voyager_ogm::config::{ConfigLoadOptions, ResolvedVoyagerConfig, execute_schema_command};
use voyager_ogm::migrations::{
    CompileMigrationOptions, DriftReport, LintReport, LintSeverity, MigrationDirection,
    MigrationPlan, StepSafety, check_plan_guardrails, compile_plan, lint_migrations_with_sum,
    load_migrations_dir, resolve_sum_path, step_statements_digest,
    verify_voyager_sum_at_if_present, write_voyager_sum_at,
};
use voyager_ogm::schema_diff::EngineTarget;
use voyager_ogm::schema_ir::SchemaDocument;

use crate::connection::{ConnectionArgs, ProfileArg, target_uri_for_cfg};
use crate::error::Failure;
use crate::output::OutputWriter;
use crate::{OutputFormat, read_input};

#[derive(Args, Debug)]
pub(crate) struct MigrateArgs {
    #[command(subcommand)]
    pub(crate) action: MigrateCommands,
}

#[derive(Subcommand, Debug)]
pub(crate) enum MigrateCommands {
    /// Show applied revisions, pending revisions, and optional live schema drift
    #[command(after_help = crate::EXIT_HELP)]
    Status {
        #[command(flatten)]
        connection: ConnectionArgs,

        /// Directory containing migration files and optional voyager.sum
        #[arg(long = "migrations-dir", visible_alias = "dir", value_name = "DIR")]
        migrations_dir: Option<PathBuf>,

        /// Optional Schema Spec v1 JSON file (`-` for stdin) to include drift check
        #[arg(long, value_name = "PATH")]
        schema: Option<String>,

        /// Trust and execute `[project] schema_command` for this invocation
        #[arg(long)]
        trust_schema_command: bool,

        /// Maximum entities sampled per label/type when checking drift
        #[arg(long, value_name = "N")]
        sample_size: Option<usize>,

        /// Optional label/type prefix filter for drift checking
        #[arg(long)]
        label_prefix: Option<String>,

        /// Exit non-zero if pending migrations, a missing checksum manifest, checksum errors,
        /// in-progress runs, or drift exist
        #[arg(long)]
        check: bool,

        /// Allow a missing `voyager.sum` manifest without failing `--check`
        #[arg(long)]
        allow_missing_sum: bool,

        /// Output format (overrides `[ui] format`)
        #[arg(short, long, value_enum)]
        format: Option<OutputFormat>,
    },

    /// Compute and print the compiled migration plan and plan hash without executing
    #[command(after_help = crate::EXIT_HELP)]
    Plan {
        #[command(flatten)]
        connection: ConnectionArgs,

        /// Directory containing migration files
        #[arg(long = "migrations-dir", visible_alias = "dir", value_name = "DIR")]
        migrations_dir: Option<PathBuf>,

        /// Migration direction (`upgrade` or `downgrade`)
        #[arg(long, default_value = "upgrade")]
        direction: String,

        /// Starting revision id when planning offline without --uri
        #[arg(long, value_name = "REV")]
        from: Option<String>,

        /// Target revision id (or `base` for downgrade)
        #[arg(long, value_name = "REV")]
        to: Option<String>,

        /// Refuse destructive steps in guardrail checks
        #[arg(long, overrides_with = "no_protected")]
        protected: bool,

        /// Allow destructive guardrail override when profile sets `protected = true`
        #[arg(long, overrides_with = "protected")]
        no_protected: bool,

        /// Explicitly allow destructive steps when --protected is set
        #[arg(long, overrides_with = "no_allow_destructive")]
        allow_destructive: bool,

        /// Disallow destructive steps even if profile sets `allow_destructive = true`
        #[arg(long, overrides_with = "allow_destructive")]
        no_allow_destructive: bool,

        /// Skip engine-unsupported statements with warnings
        #[arg(long, overrides_with = "no_allow_unsupported")]
        allow_unsupported: bool,

        /// Require all engine statements to be supported even if profile sets `allow_unsupported = true`
        #[arg(long, overrides_with = "allow_unsupported")]
        no_allow_unsupported: bool,

        /// Output format (overrides `[ui] format`)
        #[arg(short, long, value_enum)]
        format: Option<OutputFormat>,
    },

    /// Apply pending forward migrations (or print DDL with --dry-run)
    #[command(after_help = crate::EXIT_HELP)]
    Apply {
        #[command(flatten)]
        connection: ConnectionArgs,

        /// Directory containing migration files
        #[arg(long = "migrations-dir", visible_alias = "dir", value_name = "DIR")]
        migrations_dir: Option<PathBuf>,

        /// Target revision id (defaults to head or `[migrations] default_target`)
        #[arg(long, value_name = "REV")]
        to: Option<String>,

        /// Print the compiled plan without acquiring locks or executing DDL
        #[arg(long)]
        dry_run: bool,

        /// Require the computed plan hash to match this SHA-256 digest
        #[arg(long, value_name = "HASH")]
        plan_hash: Option<String>,

        /// Resume an interrupted or failed migration run from its recorded step progress
        #[arg(long)]
        resume: bool,

        /// Refuse all database changes
        #[arg(long, overrides_with = "no_read_only")]
        read_only: bool,

        /// Override profile `read_only = true`
        #[arg(long, overrides_with = "read_only")]
        no_read_only: bool,

        /// Refuse destructive steps unless --allow-destructive is supplied
        #[arg(long, overrides_with = "no_protected")]
        protected: bool,

        /// Override profile `protected = true`
        #[arg(long, overrides_with = "protected")]
        no_protected: bool,

        /// Explicitly allow destructive steps when --protected is set
        #[arg(long, overrides_with = "no_allow_destructive")]
        allow_destructive: bool,

        /// Override profile `allow_destructive = true`
        #[arg(long, overrides_with = "allow_destructive")]
        no_allow_destructive: bool,

        /// Approve specific destructive steps as `<rev>:<idx>:<digest12>` (from `migrate plan`)
        #[arg(
            long = "allow-destructive-steps",
            value_delimiter = ',',
            value_name = "REV:IDX:DIGEST"
        )]
        allow_destructive_steps: Vec<String>,

        /// Skip engine-unsupported statements with warnings
        #[arg(long, overrides_with = "no_allow_unsupported")]
        allow_unsupported: bool,

        /// Override profile `allow_unsupported = true`
        #[arg(long, overrides_with = "allow_unsupported")]
        no_allow_unsupported: bool,

        /// Lease lock TTL in seconds
        #[arg(long)]
        lock_ttl: Option<u64>,

        /// Output format (overrides `[ui] format`)
        #[arg(short, long, value_enum)]
        format: Option<OutputFormat>,
    },

    /// Roll back applied migrations to a target revision (or 1 step / `base`)
    #[command(
        long_about = "Roll back applied migrations to a target revision (or 1 step / `base`)\n\n\
                      Asks for confirmation before changing the database. `--yes` answers \
                      that prompt, and a non-interactive run without it fails with \
                      `NON_INTERACTIVE_PROMPT`. `--dry-run` prints the compiled plan \
                      without asking, acquiring locks or executing DDL.",
        after_help = crate::EXIT_HELP
    )]
    Downgrade {
        #[command(flatten)]
        connection: ConnectionArgs,

        /// Directory containing migration files
        #[arg(long = "migrations-dir", visible_alias = "dir", value_name = "DIR")]
        migrations_dir: Option<PathBuf>,

        /// Target revision id to keep, or `base` to roll back all revisions (defaults to parent of current head)
        #[arg(long, value_name = "REV")]
        to: Option<String>,

        /// Print the compiled plan without acquiring locks or executing DDL
        #[arg(long)]
        dry_run: bool,

        /// Require the computed plan hash to match this SHA-256 digest
        #[arg(long, value_name = "HASH")]
        plan_hash: Option<String>,

        /// Resume an interrupted or failed downgrade run from its recorded step progress
        #[arg(long)]
        resume: bool,

        /// Refuse all database changes
        #[arg(long, overrides_with = "no_read_only")]
        read_only: bool,

        /// Override profile `read_only = true`
        #[arg(long, overrides_with = "read_only")]
        no_read_only: bool,

        /// Refuse destructive steps unless --allow-destructive is supplied
        #[arg(long, overrides_with = "no_protected")]
        protected: bool,

        /// Override profile `protected = true`
        #[arg(long, overrides_with = "protected")]
        no_protected: bool,

        /// Explicitly allow destructive steps when --protected is set
        #[arg(long, overrides_with = "no_allow_destructive")]
        allow_destructive: bool,

        /// Override profile `allow_destructive = true`
        #[arg(long, overrides_with = "allow_destructive")]
        no_allow_destructive: bool,

        /// Approve specific destructive steps as `<rev>:<idx>:<digest12>` (from `migrate plan`)
        #[arg(
            long = "allow-destructive-steps",
            value_delimiter = ',',
            value_name = "REV:IDX:DIGEST"
        )]
        allow_destructive_steps: Vec<String>,

        /// Skip engine-unsupported statements with warnings
        #[arg(long, overrides_with = "no_allow_unsupported")]
        allow_unsupported: bool,

        /// Override profile `allow_unsupported = true`
        #[arg(long, overrides_with = "allow_unsupported")]
        no_allow_unsupported: bool,

        /// Lease lock TTL in seconds
        #[arg(long)]
        lock_ttl: Option<u64>,

        /// Output format (overrides `[ui] format`)
        #[arg(short, long, value_enum)]
        format: Option<OutputFormat>,
    },

    /// Lint migration files for ordering, missing downgrades, checksums, and engine compatibility
    #[command(after_help = crate::EXIT_HELP)]
    Lint {
        #[command(flatten)]
        profile: ProfileArg,

        /// Directory containing migration files
        #[arg(long = "migrations-dir", visible_alias = "dir", value_name = "DIR")]
        migrations_dir: Option<PathBuf>,

        /// Optional target dialect/engine for capability and compilation checks
        #[arg(long, value_name = "DIALECT")]
        dialect: Option<String>,

        /// Fail on warnings as well as errors
        #[arg(long)]
        strict: bool,

        /// Output format (overrides `[ui] format`)
        #[arg(short, long, value_enum)]
        format: Option<OutputFormat>,
    },

    /// Validate migration chain, `voyager.sum` checksums, and optional live applied checksums
    #[command(after_help = crate::EXIT_HELP)]
    Validate {
        #[command(flatten)]
        connection: ConnectionArgs,

        /// Directory containing migration files
        #[arg(long = "migrations-dir", visible_alias = "dir", value_name = "DIR")]
        migrations_dir: Option<PathBuf>,

        /// Write or refresh `voyager.sum` from the migration files on disk
        #[arg(long)]
        write_sum: bool,

        /// Allow a missing `voyager.sum` manifest without failing validation
        #[arg(long)]
        allow_missing_sum: bool,

        /// Skip live database checksum verification even when a URI/profile is configured
        #[arg(long)]
        no_db: bool,

        /// Output format (overrides `[ui] format`)
        #[arg(short, long, value_enum)]
        format: Option<OutputFormat>,
    },

    /// Report schema drift between declared models (Schema Spec v1 JSON) and a live database
    #[command(after_help = crate::EXIT_HELP)]
    Drift {
        #[command(flatten)]
        connection: ConnectionArgs,

        /// Path to declared Schema Spec v1 JSON file (`-` for stdin; falls back to `[project] schema_command`)
        #[arg(long, value_name = "PATH")]
        schema: Option<String>,

        /// Trust and execute `[project] schema_command` for this invocation
        #[arg(long)]
        trust_schema_command: bool,

        /// Maximum entities sampled per label/type
        #[arg(long, value_name = "N")]
        sample_size: Option<usize>,

        /// Optional label/type prefix filter
        #[arg(long)]
        label_prefix: Option<String>,

        /// Exit non-zero when drift is detected
        #[arg(long)]
        check: bool,

        /// Output format (overrides `[ui] format`)
        #[arg(short, long, value_enum)]
        format: Option<OutputFormat>,
    },

    /// Release a stuck migration lease lock
    #[command(
        long_about = "Release a stuck migration lease lock\n\n\
                      `--force` asks for confirmation before releasing any active lock. \
                      `--yes` answers that prompt, and a non-interactive run without it \
                      fails with `NON_INTERACTIVE_PROMPT`. Unlocking a lock held by \
                      `--owner` does not prompt.",
        after_help = crate::EXIT_HELP
    )]
    Unlock {
        #[command(flatten)]
        connection: ConnectionArgs,

        /// Release lock only if currently held by this owner id
        #[arg(long)]
        owner: Option<String>,

        /// Force-release any active lock regardless of owner
        #[arg(long)]
        force: bool,

        /// Refuse all database changes
        #[arg(long, overrides_with = "no_read_only")]
        read_only: bool,

        /// Override profile `read_only = true`
        #[arg(long, overrides_with = "read_only")]
        no_read_only: bool,

        /// Output format (overrides `[ui] format`)
        #[arg(short, long, value_enum)]
        format: Option<OutputFormat>,
    },

    /// Inspect or clear interrupted migration progress checkpoints
    #[command(after_help = crate::EXIT_HELP)]
    Progress {
        #[command(subcommand)]
        action: ProgressCommands,
    },
}

#[derive(Subcommand, Debug)]
pub(crate) enum ProgressCommands {
    /// Clear recorded migration progress checkpoint(s)
    #[command(
        long_about = "Clear recorded migration progress checkpoint(s)\n\n\
                      Asks for confirmation before changing the database. `--yes` answers \
                      that prompt, and a non-interactive run without it fails with \
                      `NON_INTERACTIVE_PROMPT`.",
        after_help = crate::EXIT_HELP
    )]
    Clear {
        #[command(flatten)]
        connection: ConnectionArgs,

        /// Optional revision id to clear (clears all progress rows when omitted)
        #[arg(long)]
        revision: Option<String>,

        /// Refuse all database changes
        #[arg(long, overrides_with = "no_read_only")]
        read_only: bool,

        /// Override profile `read_only = true`
        #[arg(long, overrides_with = "read_only")]
        no_read_only: bool,

        /// Output format (overrides `[ui] format`)
        #[arg(short, long, value_enum)]
        format: Option<OutputFormat>,
    },
}

impl MigrateArgs {
    pub(crate) fn label(&self) -> String {
        match &self.action {
            MigrateCommands::Status { .. } => "migrate status".to_string(),
            MigrateCommands::Plan { .. } => "migrate plan".to_string(),
            MigrateCommands::Apply { .. } => "migrate apply".to_string(),
            MigrateCommands::Downgrade { .. } => "migrate downgrade".to_string(),
            MigrateCommands::Lint { .. } => "migrate lint".to_string(),
            MigrateCommands::Validate { .. } => "migrate validate".to_string(),
            MigrateCommands::Drift { .. } => "migrate drift".to_string(),
            MigrateCommands::Unlock { .. } => "migrate unlock".to_string(),
            MigrateCommands::Progress {
                action: ProgressCommands::Clear { .. },
            } => "migrate progress clear".to_string(),
        }
    }

    pub(crate) fn output_format(&self) -> Option<OutputFormat> {
        match &self.action {
            MigrateCommands::Status { format, .. }
            | MigrateCommands::Plan { format, .. }
            | MigrateCommands::Apply { format, .. }
            | MigrateCommands::Downgrade { format, .. }
            | MigrateCommands::Lint { format, .. }
            | MigrateCommands::Validate { format, .. }
            | MigrateCommands::Drift { format, .. }
            | MigrateCommands::Unlock { format, .. } => *format,
            MigrateCommands::Progress {
                action: ProgressCommands::Clear { format, .. },
            } => *format,
        }
    }
}

fn map_core_err(command: &str, err: voyager_ogm::Error) -> Failure {
    let code = match &err {
        voyager_ogm::Error::IoError(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::NotADirectory
                    | std::io::ErrorKind::IsADirectory
                    | std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::InvalidInput
            ) =>
        {
            voyager_ogm::ErrorCode::InvalidPath
        }
        _ => err.code(),
    };
    Failure::new(code, err.to_string()).with_command(format!("migrate {command}"))
}

fn map_net_err(command: &str, err: NetError) -> Failure {
    Failure::new(err.code(), describe_error(&err)).with_command(format!("migrate {command}"))
}

fn invalid_input(command: &str, message: impl Into<String>) -> Failure {
    Failure::new(voyager_ogm::ErrorCode::InvalidInput, message)
        .with_command(format!("migrate {command}"))
}

fn parse_engine_target(command: &str, raw: &str) -> Result<EngineTarget, Failure> {
    EngineTarget::parse(raw, None).map_err(|_| {
        invalid_input(
            command,
            format!(
                "unknown dialect '{raw}'; choose from: postgres_pgq, duck_pgq, age, neo4j_community, neo4j_enterprise, memgraph, falkordb"
            ),
        )
    })
}

/// Rejects a migrations path that is missing, not a directory, or unreadable
/// before the loader can report it as a generic migration error.
fn validate_migrations_dir(command: &str, path: &Path) -> Result<(), Failure> {
    let failure = |message: String| {
        Failure::new(voyager_ogm::ErrorCode::InvalidPath, message)
            .with_command(format!("migrate {command}"))
            .with_context("path", Value::String(path.display().to_string()))
    };
    match std::fs::metadata(path) {
        Ok(metadata) if metadata.is_dir() => Ok(()),
        Ok(_) => Err(failure(format!(
            "migrations directory '{}' is not a directory",
            path.display()
        ))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(failure(format!(
            "migrations directory '{}' does not exist",
            path.display()
        ))),
        Err(error) => Err(failure(format!(
            "cannot read migrations directory '{}': {error}",
            path.display()
        ))),
    }
}

fn engine_product_for_target(target: EngineTarget) -> (&'static str, &'static str) {
    match target {
        EngineTarget::PostgresPgq => ("postgresql", "postgres"),
        EngineTarget::DuckPgq => ("duckdb", "duckdb"),
        EngineTarget::Age => ("age", "postgres"),
        EngineTarget::Neo4jCommunity | EngineTarget::Neo4jEnterprise => ("neo4j", "bolt"),
        EngineTarget::Memgraph => ("memgraph", "bolt"),
        EngineTarget::FalkorDb => ("falkordb", "redis"),
        _ => ("unknown", "unknown"),
    }
}

/// Standardises migration reports on `engine` (server product), `protocol`
/// (wire protocol), and `engine_target` (capability profile).
///
/// `target` is the typed engine profile carried by the report; `connected` is
/// `false` for offline commands that never handshake, which report `engine: null`
/// instead of guessing a product from the dialect.
fn migrate_report_value(mut value: Value, target: Option<EngineTarget>, connected: bool) -> Value {
    let Some(document) = value.as_object_mut() else {
        return value;
    };
    let _ = document.remove("engine");
    let engine = match (target, connected) {
        (Some(target), true) => Value::String(engine_product_for_target(target).0.to_string()),
        _ => Value::Null,
    };
    document.insert("engine".to_string(), engine);
    if let Some(target) = target {
        let (_, protocol) = engine_product_for_target(target);
        document.insert("protocol".to_string(), Value::String(protocol.to_string()));
        document.insert(
            "engine_target".to_string(),
            Value::String(target.as_str().to_string()),
        );
    }
    value
}

fn parse_declared_schema(command: &str, path: &str) -> Result<SchemaDocument, Failure> {
    let text =
        read_input(path).map_err(|f| f.with_default_command(format!("migrate {command}")))?;
    SchemaDocument::from_json_str(&text).map_err(|err| map_core_err(command, err))
}

fn parse_direction(raw: &str) -> Result<MigrationDirection, Failure> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "upgrade" | "up" => Ok(MigrationDirection::Upgrade),
        "downgrade" | "down" => Ok(MigrationDirection::Downgrade),
        _ => Err(invalid_input(
            "plan",
            format!("Invalid direction '{raw}'; expected 'upgrade' or 'downgrade'"),
        )),
    }
}

fn resolve_tri_bool(positive: bool, negative: bool) -> Option<bool> {
    if positive {
        Some(true)
    } else if negative {
        Some(false)
    } else {
        None
    }
}

fn normalize_upgrade_target(raw: Option<String>) -> Option<String> {
    raw.filter(|value| !value.eq_ignore_ascii_case("head"))
}

fn load_migrate_config(
    command: &str,
    connection: &ConnectionArgs,
    env_file: Option<PathBuf>,
    opts: ConfigLoadOptions,
    out: &OutputWriter,
) -> Result<ResolvedVoyagerConfig, Failure> {
    crate::connection::resolve_config_with(
        &format!("migrate {command}"),
        connection,
        env_file,
        opts,
        out,
    )
}

/// Loads migration configuration without protocol dialect inference for offline linting.
fn load_migrate_config_offline(
    command: &str,
    connection: &ConnectionArgs,
    env_file: Option<PathBuf>,
    opts: ConfigLoadOptions,
    out: &OutputWriter,
) -> Result<ResolvedVoyagerConfig, Failure> {
    crate::connection::resolve_config_with_inference(
        &format!("migrate {command}"),
        connection,
        env_file,
        opts,
        false,
        out,
    )
}

fn explicit_dialect_override(
    cfg: &ResolvedVoyagerConfig,
    cli_dialect: Option<&str>,
) -> Option<String> {
    if let Some(d) = cli_dialect {
        return Some(d.to_string());
    }
    if cfg.active_profile.is_some()
        || cfg.lookup_env("VOYAGER_DIALECT").is_some()
        || cfg.effective.dialect.eq_ignore_ascii_case("age")
    {
        return Some(cfg.effective.dialect.clone());
    }
    None
}

fn emit_step_warnings_stderr(res: &MigrationApplyResult, out: &OutputWriter) {
    if res.dry_run {
        return;
    }
    for rev in &res.plan.revisions {
        for step in &rev.steps {
            for warn in &step.warnings {
                if let Some(detail) = warn.strip_prefix("DUCKPGQ_DDL_NOT_TRANSACTIONAL: ") {
                    out.warn_coded(
                        "DUCKPGQ_DDL_NOT_TRANSACTIONAL",
                        &format!("[{} step {}] {detail}", rev.id, step.step_index),
                    );
                } else {
                    out.warn(&format!("[{} step {}] {warn}", rev.id, step.step_index));
                }
            }
            for unsup in &step.unsupported {
                out.warn(&format!(
                    "[{} step {} unsupported] {unsup}",
                    rev.id, step.step_index
                ));
            }
        }
    }
}

/// Confirms an explicit `--no-read-only` / `--no-protected` override when the active
/// profile set that guardrail.
///
/// Returns `Ok(true)` without prompting when nothing is loosened, and `Ok(false)` after
/// reporting a clean cancellation when the user declines.
fn confirm_guardrail_loosening(
    command: &str,
    cfg: &ResolvedVoyagerConfig,
    no_read_only: bool,
    no_protected: bool,
    out: &OutputWriter,
) -> Result<bool, Failure> {
    let Some(profile_name) = cfg.active_profile.as_deref() else {
        return Ok(true);
    };
    let Some(profile) = cfg.profiles.get(profile_name) else {
        return Ok(true);
    };
    for (flag, guardrail, enabled) in [
        (
            "--no-read-only",
            "read_only",
            no_read_only && profile.read_only,
        ),
        (
            "--no-protected",
            "protected",
            no_protected && profile.protected,
        ),
    ] {
        if !enabled {
            continue;
        }
        let message = format!(
            "migrate {command}: {flag} loosens profile '{profile_name}' guardrail {guardrail} = true"
        );
        out.warn_coded("PROFILE_GUARDRAIL_OVERRIDDEN", &message);
        if !out
            .confirm(&format!(
                "Loosen the {guardrail} guardrail from profile '{profile_name}'?"
            ))
            .map_err(|f| f.with_default_command(format!("migrate {command}")))?
        {
            out.cancelled();
            return Ok(false);
        }
    }
    Ok(true)
}

/// Confirms a destructive migration action, reporting a declined prompt as a clean cancel.
fn confirm_migration_action(
    command: &str,
    prompt: &str,
    out: &OutputWriter,
) -> Result<bool, Failure> {
    if out
        .confirm(prompt)
        .map_err(|failure| failure.with_default_command(command))?
    {
        return Ok(true);
    }
    out.cancelled();
    Ok(false)
}

fn emit_guardrail_override_warnings(cfg: &ResolvedVoyagerConfig, out: &OutputWriter) {
    if cfg.effective.allow_destructive {
        out.warn("allow_destructive=true is active; destructive migration steps will execute");
    }
    if cfg.effective.allow_unsupported {
        out.warn("allow_unsupported=true is active; engine-unsupported statements will be skipped");
    }
}

fn resolve_cfg_uri(command: &str, cfg: &ResolvedVoyagerConfig) -> Result<ParsedUri, Failure> {
    let (parsed, _) = target_uri_for_cfg(&format!("migrate {command}"), cfg)?;
    Ok(parsed)
}

fn resolve_schema_input(
    command: &str,
    schema_path: Option<&str>,
    cfg: &ResolvedVoyagerConfig,
    trust_schema_command: bool,
) -> Result<Option<SchemaDocument>, Failure> {
    if let Some(path) = schema_path {
        return Ok(Some(parse_declared_schema(command, path)?));
    }
    let Some(cmd) = cfg.project.schema_command.as_deref() else {
        return Ok(None);
    };
    let root = cfg
        .project_root
        .as_deref()
        .unwrap_or_else(|| std::path::Path::new("."));
    let raw_json = execute_schema_command(root, cmd, trust_schema_command, None)
        .map_err(|err| map_core_err(command, err))?;
    let doc = SchemaDocument::from_json_str(&raw_json).map_err(|err| map_core_err(command, err))?;
    Ok(Some(doc))
}

pub(crate) async fn run_migrate(
    args: MigrateArgs,
    env_file: Option<PathBuf>,
    out: &OutputWriter,
) -> Result<(), Failure> {
    let default_format = out.settings().format;
    match args.action {
        MigrateCommands::Status {
            connection,
            migrations_dir,
            schema,
            trust_schema_command,
            sample_size,
            label_prefix,
            check,
            allow_missing_sum,
            format,
        } => {
            let fmt = format.unwrap_or(default_format);
            let cfg = load_migrate_config(
                "status",
                &connection,
                env_file,
                ConfigLoadOptions::new().with_migrations_dir(migrations_dir.clone()),
                out,
            )?;
            let parsed = resolve_cfg_uri("status", &cfg)?;
            let migrations_dir = migrations_dir.unwrap_or_else(|| cfg.migrations.directory.clone());
            validate_migrations_dir("status", &migrations_dir)?;
            let declared =
                resolve_schema_input("status", schema.as_deref(), &cfg, trust_schema_command)?;
            let drift_opts = DriftOptions::new()
                .with_sample_size(sample_size.unwrap_or(cfg.defaults.sample_size))
                .with_label_prefix(label_prefix)
                .with_graph_name(cfg.effective.graph_name.clone())
                .with_database(cfg.effective.database.clone())
                .with_dialect(explicit_dialect_override(&cfg, None))
                .with_sum_file(cfg.migrations.sum_file.clone());
            let report = {
                let _spin = out.spinner("Checking migration status...");
                crate::exec_cmd::run_with_cancel("migrate status", async {
                    status(
                        &parsed,
                        &migrations_dir,
                        declared.as_ref(),
                        Some(&drift_opts),
                    )
                    .await
                    .map_err(|e| map_net_err("status", e))
                })
                .await?
            };
            let report_value = migrate_report_value(
                serde_json::to_value(&report).unwrap_or_default(),
                Some(report.engine),
                true,
            );
            if check {
                let mut reasons = Vec::new();
                if !report.pending.is_empty() {
                    reasons.push(format!("{} pending revision(s)", report.pending.len()));
                }
                if report.in_progress.is_some() {
                    reasons.push("interrupted migration in progress".to_string());
                }
                if !report.checksum_manifest_present && !allow_missing_sum {
                    reasons.push("missing voyager.sum checksum manifest".to_string());
                }
                if !report.checksum_errors.is_empty() {
                    reasons.push(format!(
                        "{} checksum error(s)",
                        report.checksum_errors.len()
                    ));
                }
                if report.drift.as_ref().is_some_and(|d| d.has_drift) {
                    reasons.push("schema drift detected".to_string());
                }
                if !reasons.is_empty() {
                    return Err(map_core_err(
                        "status",
                        voyager_ogm::Error::MigrationCheckFailed(reasons.join("; ")),
                    )
                    .with_context("report", report_value));
                }
            }
            print_output(out, fmt, Ok(report_value), || render_status_text(&report));
            Ok(())
        }
        MigrateCommands::Plan {
            connection,
            migrations_dir,
            direction,
            from,
            to,
            protected,
            no_protected,
            allow_destructive,
            no_allow_destructive,
            allow_unsupported,
            no_allow_unsupported,
            format,
        } => {
            let fmt = format.unwrap_or(default_format);
            if connection.uri.is_some() && connection.dialect.is_some() {
                return Err(invalid_input(
                    "plan",
                    "Cannot pass both --uri and --dialect to `voyager migrate plan`",
                ));
            }
            let dir_kind = parse_direction(&direction)?;
            let cli_dialect = connection.dialect.clone();
            let cfg = load_migrate_config(
                "plan",
                &connection,
                env_file,
                ConfigLoadOptions::new()
                    .with_migrations_dir(migrations_dir.clone())
                    .with_protected(resolve_tri_bool(protected, no_protected))
                    .with_allow_destructive(resolve_tri_bool(
                        allow_destructive,
                        no_allow_destructive,
                    ))
                    .with_allow_unsupported(resolve_tri_bool(
                        allow_unsupported,
                        no_allow_unsupported,
                    )),
                out,
            )?;
            if !confirm_guardrail_loosening("plan", &cfg, false, no_protected, out)? {
                return Ok(());
            }
            let migrations_dir = migrations_dir.unwrap_or_else(|| cfg.migrations.directory.clone());
            let effective_to = if dir_kind == MigrationDirection::Upgrade {
                normalize_upgrade_target(to.or_else(|| cfg.migrations.default_target.clone()))
            } else {
                to
            };
            emit_guardrail_override_warnings(&cfg, out);

            let plan_result = if cfg.effective.uri.is_some() && cli_dialect.is_none() {
                let parsed = resolve_cfg_uri("plan", &cfg)?;
                validate_migrations_dir("plan", &migrations_dir)?;
                let opts = MigrationRunOptions::new()
                    .with_migrations_dir(migrations_dir)
                    .with_sum_file(cfg.migrations.sum_file.clone())
                    .with_to(effective_to)
                    .with_protected(cfg.effective.protected)
                    .with_allow_destructive(cfg.effective.allow_destructive)
                    .with_allow_unsupported(cfg.effective.allow_unsupported)
                    .with_graph_name(cfg.effective.graph_name.clone())
                    .with_database(cfg.effective.database.clone())
                    .with_dialect(explicit_dialect_override(&cfg, None));
                let _spin = out.spinner("Planning migrations...");
                let plan = crate::exec_cmd::run_with_cancel("migrate plan", async {
                    live_plan(&parsed, dir_kind, &opts)
                        .await
                        .map_err(|e| map_net_err("plan", e))
                })
                .await?;
                (plan, true)
            } else if cli_dialect.is_some()
                || cfg.active_profile.is_some()
                || cfg.lookup_env("VOYAGER_DIALECT").is_some()
            {
                let dial = cli_dialect.unwrap_or_else(|| cfg.effective.dialect.clone());
                let target = parse_engine_target("plan", &dial)?;
                validate_migrations_dir("plan", &migrations_dir)?;
                let chain =
                    load_migrations_dir(&migrations_dir).map_err(|e| map_core_err("plan", e))?;
                let sum_path =
                    resolve_sum_path(&migrations_dir, cfg.migrations.sum_file.as_deref());
                verify_voyager_sum_at_if_present(&sum_path, &chain)
                    .map_err(|e| map_core_err("plan", e))?;
                let configured_uri = cfg
                    .effective
                    .uri
                    .as_deref()
                    .and_then(|u| ParsedUri::parse(u).ok())
                    .filter(|parsed| match parsed.protocol {
                        DatabaseProtocol::Bolt => matches!(
                            target,
                            EngineTarget::Neo4jCommunity
                                | EngineTarget::Neo4jEnterprise
                                | EngineTarget::Memgraph
                        ),
                        DatabaseProtocol::Redis => target == EngineTarget::FalkorDb,
                        DatabaseProtocol::Postgres => {
                            matches!(target, EngineTarget::PostgresPgq | EngineTarget::Age)
                        }
                        DatabaseProtocol::DuckDb => target == EngineTarget::DuckPgq,
                        _ => false,
                    });
                let identity = resolve_migration_target_identity(
                    configured_uri.as_ref(),
                    target,
                    cfg.effective.graph_name.as_deref(),
                    cfg.effective.database.as_deref(),
                )
                .map_err(|e| map_net_err("plan", e))?;
                let opts = CompileMigrationOptions::new()
                    .with_graph_name(identity.graph_name)
                    .with_database(identity.database)
                    .with_allow_unsupported(cfg.effective.allow_unsupported)
                    .with_protected(cfg.effective.protected)
                    .with_allow_destructive(cfg.effective.allow_destructive);
                let compiled = compile_plan(
                    &chain,
                    dir_kind,
                    from.as_deref(),
                    effective_to.as_deref(),
                    target,
                    &opts,
                )
                .map_err(|e| map_core_err("plan", e))?;
                check_plan_guardrails(&compiled, &opts).map_err(|e| map_core_err("plan", e))?;
                (compiled, false)
            } else {
                return Err(invalid_input(
                    "plan",
                    "Either --uri or --dialect must be provided to `voyager migrate plan`",
                ));
            };
            let (plan_result, connected) = plan_result;
            let plan_value = migrate_report_value(
                serde_json::to_value(&plan_result).unwrap_or_default(),
                Some(plan_result.engine),
                connected,
            );
            print_output(out, fmt, Ok(plan_value), || render_plan_text(&plan_result));
            Ok(())
        }
        MigrateCommands::Apply {
            connection,
            migrations_dir,
            to,
            dry_run,
            plan_hash,
            resume,
            read_only,
            no_read_only,
            protected,
            no_protected,
            allow_destructive,
            no_allow_destructive,
            allow_destructive_steps,
            allow_unsupported,
            no_allow_unsupported,
            lock_ttl,
            format,
        } => {
            let fmt = format.unwrap_or(default_format);
            let cfg = load_migrate_config(
                "apply",
                &connection,
                env_file,
                ConfigLoadOptions::new()
                    .with_migrations_dir(migrations_dir.clone())
                    .with_read_only(resolve_tri_bool(read_only, no_read_only))
                    .with_protected(resolve_tri_bool(protected, no_protected))
                    .with_allow_destructive(resolve_tri_bool(
                        allow_destructive,
                        no_allow_destructive,
                    ))
                    .with_allow_unsupported(resolve_tri_bool(
                        allow_unsupported,
                        no_allow_unsupported,
                    )),
                out,
            )?;
            if !confirm_guardrail_loosening("apply", &cfg, no_read_only, no_protected, out)? {
                return Ok(());
            }
            let parsed = resolve_cfg_uri("apply", &cfg)?;
            emit_guardrail_override_warnings(&cfg, out);
            let migrations_dir = migrations_dir.unwrap_or_else(|| cfg.migrations.directory.clone());
            validate_migrations_dir("apply", &migrations_dir)?;
            let opts = MigrationRunOptions::new()
                .with_migrations_dir(migrations_dir)
                .with_sum_file(cfg.migrations.sum_file.clone())
                .with_to(normalize_upgrade_target(
                    to.or_else(|| cfg.migrations.default_target.clone()),
                ))
                .with_dry_run(dry_run)
                .with_plan_hash(plan_hash)
                .with_resume(resume)
                .with_read_only(cfg.effective.read_only)
                .with_protected(cfg.effective.protected)
                .with_allow_destructive(cfg.effective.allow_destructive)
                .with_allow_destructive_steps(allow_destructive_steps)
                .with_allow_unsupported(cfg.effective.allow_unsupported)
                .with_graph_name(cfg.effective.graph_name.clone())
                .with_database(cfg.effective.database.clone())
                .with_dialect(explicit_dialect_override(&cfg, None))
                .with_lock_ttl_seconds(lock_ttl.unwrap_or(cfg.migrations.lock_ttl_seconds));
            let result = {
                let _spin = out.spinner("Applying migrations...");
                crate::exec_cmd::run_with_cancel("migrate apply", async {
                    upgrade(&parsed, &opts)
                        .await
                        .map_err(|e| map_net_err("apply", e))
                })
                .await?
            };
            emit_step_warnings_stderr(&result, out);
            let result_value = migrate_report_value(
                serde_json::to_value(&result).unwrap_or_default(),
                Some(result.engine),
                true,
            );
            print_output(out, fmt, Ok(result_value), || render_apply_text(&result));
            Ok(())
        }
        MigrateCommands::Downgrade {
            connection,
            migrations_dir,
            to,
            dry_run,
            plan_hash,
            resume,
            read_only,
            no_read_only,
            protected,
            no_protected,
            allow_destructive,
            no_allow_destructive,
            allow_destructive_steps,
            allow_unsupported,
            no_allow_unsupported,
            lock_ttl,
            format,
        } => {
            let fmt = format.unwrap_or(default_format);
            let cfg = load_migrate_config(
                "downgrade",
                &connection,
                env_file,
                ConfigLoadOptions::new()
                    .with_migrations_dir(migrations_dir.clone())
                    .with_read_only(resolve_tri_bool(read_only, no_read_only))
                    .with_protected(resolve_tri_bool(protected, no_protected))
                    .with_allow_destructive(resolve_tri_bool(
                        allow_destructive,
                        no_allow_destructive,
                    ))
                    .with_allow_unsupported(resolve_tri_bool(
                        allow_unsupported,
                        no_allow_unsupported,
                    )),
                out,
            )?;
            if !confirm_guardrail_loosening("downgrade", &cfg, no_read_only, no_protected, out)? {
                return Ok(());
            }
            let parsed = resolve_cfg_uri("downgrade", &cfg)?;
            emit_guardrail_override_warnings(&cfg, out);
            let migrations_dir = migrations_dir.unwrap_or_else(|| cfg.migrations.directory.clone());
            validate_migrations_dir("downgrade", &migrations_dir)?;
            let opts = MigrationRunOptions::new()
                .with_migrations_dir(migrations_dir)
                .with_sum_file(cfg.migrations.sum_file.clone())
                .with_to(to)
                .with_dry_run(dry_run)
                .with_plan_hash(plan_hash)
                .with_resume(resume)
                .with_read_only(cfg.effective.read_only)
                .with_protected(cfg.effective.protected)
                .with_allow_destructive(cfg.effective.allow_destructive)
                .with_allow_destructive_steps(allow_destructive_steps)
                .with_allow_unsupported(cfg.effective.allow_unsupported)
                .with_graph_name(cfg.effective.graph_name.clone())
                .with_database(cfg.effective.database.clone())
                .with_dialect(explicit_dialect_override(&cfg, None))
                .with_lock_ttl_seconds(lock_ttl.unwrap_or(cfg.migrations.lock_ttl_seconds));
            // A dry run takes no lock and executes no DDL, so it never asks for confirmation
            // (matching `migrate apply --dry-run`).
            if !dry_run
                && !confirm_migration_action(
                    "downgrade",
                    &format!(
                        "Roll back migrations in '{}'?",
                        opts.migrations_dir.display()
                    ),
                    out,
                )?
            {
                return Ok(());
            }
            let result = {
                let _spin = out.spinner("Rolling back migrations...");
                crate::exec_cmd::run_with_cancel("migrate downgrade", async {
                    downgrade(&parsed, &opts)
                        .await
                        .map_err(|e| map_net_err("downgrade", e))
                })
                .await?
            };
            emit_step_warnings_stderr(&result, out);
            let result_value = migrate_report_value(
                serde_json::to_value(&result).unwrap_or_default(),
                Some(result.engine),
                true,
            );
            print_output(out, fmt, Ok(result_value), || render_apply_text(&result));
            Ok(())
        }
        MigrateCommands::Lint {
            profile,
            migrations_dir,
            dialect,
            strict,
            format,
        } => {
            let fmt = format.unwrap_or(default_format);
            let cli_dialect = dialect.clone();
            let connection = ConnectionArgs {
                profile: profile.clone(),
                dialect,
                ..ConnectionArgs::default()
            };
            let cfg = load_migrate_config_offline(
                "lint",
                &connection,
                env_file,
                ConfigLoadOptions::new().with_migrations_dir(migrations_dir.clone()),
                out,
            )?;
            let migrations_dir = migrations_dir.unwrap_or_else(|| cfg.migrations.directory.clone());
            validate_migrations_dir("lint", &migrations_dir)?;
            let effective_dialect = cli_dialect.or_else(|| {
                if profile.profile.is_some() || cfg.active_profile.is_some() {
                    Some(cfg.effective.dialect.clone())
                } else {
                    None
                }
            });
            let target = match effective_dialect.as_deref() {
                Some(d) => Some(parse_engine_target("lint", d)?),
                None => None,
            };
            let report = lint_migrations_with_sum(
                &migrations_dir,
                cfg.migrations.sum_file.as_deref(),
                target,
            )
            .map_err(|e| map_core_err("lint", e))?;
            let has_warnings = report
                .issues
                .iter()
                .any(|i| i.severity == LintSeverity::Warning);
            let strict_failed = report.valid && strict && has_warnings;
            let mut report_value = migrate_report_value(
                serde_json::to_value(&report).unwrap_or_default(),
                target,
                false,
            );
            if strict_failed {
                report_value["valid"] = Value::Bool(false);
                report_value["strict"] = Value::Bool(true);
            }
            if !report.valid || strict_failed {
                return Err(map_core_err(
                    "lint",
                    voyager_ogm::Error::MigrationError(format!(
                        "Migration lint failed with {} issue(s)",
                        report.issues.len()
                    )),
                )
                .with_context("report", report_value));
            }
            print_output(out, fmt, Ok(report_value), || render_lint_text(&report));
            Ok(())
        }
        MigrateCommands::Validate {
            connection,
            migrations_dir,
            write_sum,
            allow_missing_sum,
            no_db,
            format,
        } => {
            let fmt = format.unwrap_or(default_format);
            let cfg = load_migrate_config(
                "validate",
                &connection,
                env_file,
                ConfigLoadOptions::new().with_migrations_dir(migrations_dir.clone()),
                out,
            )?;
            let check_db = !no_db && cfg.effective.uri.is_some();
            let migrations_dir = migrations_dir.unwrap_or_else(|| cfg.migrations.directory.clone());
            validate_migrations_dir("validate", &migrations_dir)?;
            let chain =
                load_migrations_dir(&migrations_dir).map_err(|e| map_core_err("validate", e))?;
            let sum_path = resolve_sum_path(&migrations_dir, cfg.migrations.sum_file.as_deref());
            if write_sum {
                write_voyager_sum_at(&sum_path, &chain).map_err(|e| map_core_err("validate", e))?;
            }
            let manifest_present = verify_voyager_sum_at_if_present(&sum_path, &chain)
                .map_err(|e| map_core_err("validate", e))?;

            let mut errors = Vec::new();
            if !manifest_present && !allow_missing_sum {
                errors.push(format!(
                    "Missing checksum manifest '{}'; pass --write-sum to create it or --allow-missing-sum to bypass",
                    sum_path.display()
                ));
            }
            if check_db {
                let parsed = resolve_cfg_uri("validate", &cfg)?;
                let drift_opts = DriftOptions::new()
                    .with_graph_name(cfg.effective.graph_name.clone())
                    .with_database(cfg.effective.database.clone())
                    .with_dialect(explicit_dialect_override(&cfg, None))
                    .with_sum_file(cfg.migrations.sum_file.clone());
                let st = {
                    let _spin = out.spinner("Validating migrations against database...");
                    crate::exec_cmd::run_with_cancel("migrate validate", async {
                        status(&parsed, &migrations_dir, None, Some(&drift_opts))
                            .await
                            .map_err(|e| map_net_err("validate", e))
                    })
                    .await?
                };
                errors.extend(st.checksum_errors);
            }
            let valid = errors.is_empty();
            let payload = json!({
                "valid": valid,
                "revisions": chain.revisions.iter().map(|r| &r.revision.id).collect::<Vec<_>>(),
                "head": chain.head().map(|r| &r.revision.id),
                "checksum_manifest_present": manifest_present,
                "wrote_sum": write_sum,
                "errors": errors,
            });
            if !valid {
                let joined = errors.join("; ");
                let err = if joined.to_ascii_lowercase().contains("checksum mismatch") {
                    voyager_ogm::Error::MigrationChecksumMismatch(joined)
                } else {
                    voyager_ogm::Error::MigrationError(joined)
                };
                return Err(map_core_err("validate", err).with_context("report", payload));
            }
            print_output(out, fmt, Ok(payload), || {
                format!(
                    "valid: {valid}\nrevisions: {}\nhead: {}\nvoyager.sum: {}",
                    chain.revisions.len(),
                    chain
                        .head()
                        .map(|r| r.revision.id.as_str())
                        .unwrap_or("(none)"),
                    if manifest_present {
                        "verified"
                    } else {
                        "absent"
                    }
                )
            });
            Ok(())
        }
        MigrateCommands::Drift {
            connection,
            schema,
            trust_schema_command,
            sample_size,
            label_prefix,
            check,
            format,
        } => {
            let fmt = format.unwrap_or(default_format);
            let cfg = load_migrate_config(
                "drift",
                &connection,
                env_file,
                ConfigLoadOptions::default(),
                out,
            )?;
            let parsed = resolve_cfg_uri("drift", &cfg)?;
            let declared =
                resolve_schema_input("drift", schema.as_deref(), &cfg, trust_schema_command)?
                    .ok_or_else(|| {
                        invalid_input(
                            "drift",
                            "Either --schema or [project] schema_command must be configured for `voyager migrate drift`",
                        )
                    })?;
            let opts = DriftOptions::new()
                .with_sample_size(sample_size.unwrap_or(cfg.defaults.sample_size))
                .with_label_prefix(label_prefix)
                .with_graph_name(cfg.effective.graph_name.clone())
                .with_database(cfg.effective.database.clone())
                .with_dialect(explicit_dialect_override(&cfg, None))
                .with_sum_file(cfg.migrations.sum_file.clone());
            let report = {
                let _spin = out.spinner("Checking schema drift...");
                crate::exec_cmd::run_with_cancel("migrate drift", async {
                    drift_report(&parsed, &declared, &opts)
                        .await
                        .map_err(|e| map_net_err("drift", e))
                })
                .await?
            };
            let report_value = migrate_report_value(
                serde_json::to_value(&report).unwrap_or_default(),
                Some(report.engine),
                true,
            );
            if check && report.has_drift {
                return Err(map_core_err(
                    "drift",
                    voyager_ogm::Error::MigrationCheckFailed(format!(
                        "Schema drift detected on '{}' ({} change(s))",
                        report.engine,
                        report.diff.changes.len()
                    )),
                )
                .with_context("report", report_value));
            }
            print_output(out, fmt, Ok(report_value), || render_drift_text(&report));
            Ok(())
        }
        MigrateCommands::Unlock {
            connection,
            owner,
            force,
            read_only,
            no_read_only,
            format,
        } => {
            let fmt = format.unwrap_or(default_format);
            if owner.is_none() && !force {
                return Err(invalid_input(
                    "unlock",
                    "Pass --owner <id> or --force to release a migration lock",
                ));
            }
            let cfg = load_migrate_config(
                "unlock",
                &connection,
                env_file,
                ConfigLoadOptions::new().with_read_only(resolve_tri_bool(read_only, no_read_only)),
                out,
            )?;
            if !confirm_guardrail_loosening("unlock", &cfg, no_read_only, false, out)? {
                return Ok(());
            }
            if cfg.effective.read_only {
                return Err(map_core_err(
                    "unlock",
                    voyager_ogm::Error::MigrationGuardrailBlocked(
                        "Operation refused: connection/runner is in read-only mode (--read-only / profile read_only)"
                            .to_string(),
                    ),
                ));
            }
            let parsed = resolve_cfg_uri("unlock", &cfg)?;
            let owner_filter = if force { None } else { owner.as_deref() };
            if force
                && !confirm_migration_action(
                    "unlock",
                    &format!(
                        "Force-release the migration lock for '{}'?",
                        cfg.effective
                            .graph_name
                            .as_deref()
                            .unwrap_or("the default graph")
                    ),
                    out,
                )?
            {
                return Ok(());
            }
            let released = {
                let _spin = out.spinner("Releasing migration lock...");
                crate::exec_cmd::run_with_cancel("migrate unlock", async {
                    force_release_migration_lock(
                        &parsed,
                        cfg.effective.graph_name.as_deref(),
                        cfg.effective.database.as_deref(),
                        explicit_dialect_override(&cfg, None).as_deref(),
                        owner_filter,
                    )
                    .await
                    .map_err(|e| map_net_err("unlock", e))
                })
                .await?
            };
            print_output(
                out,
                fmt,
                Ok(json!({
                    "released": released,
                    "owner": owner_filter,
                    "forced": force && released,
                })),
                || {
                    if released {
                        "Migration lock released.\n".to_string()
                    } else {
                        "No matching migration lock found.\n".to_string()
                    }
                },
            );
            Ok(())
        }
        MigrateCommands::Progress {
            action:
                ProgressCommands::Clear {
                    connection,
                    revision,
                    read_only,
                    no_read_only,
                    format,
                },
        } => {
            let fmt = format.unwrap_or(default_format);
            let cfg = load_migrate_config(
                "progress clear",
                &connection,
                env_file,
                ConfigLoadOptions::new().with_read_only(resolve_tri_bool(read_only, no_read_only)),
                out,
            )?;
            if !confirm_guardrail_loosening("progress clear", &cfg, no_read_only, false, out)? {
                return Ok(());
            }
            if cfg.effective.read_only {
                return Err(map_core_err(
                    "progress clear",
                    voyager_ogm::Error::MigrationGuardrailBlocked(
                        "Operation refused: connection/runner is in read-only mode (--read-only / profile read_only)"
                            .to_string(),
                    ),
                ));
            }
            let parsed = resolve_cfg_uri("progress clear", &cfg)?;
            let prompt = revision.as_deref().map_or_else(
                || "Clear all recorded migration progress?".to_string(),
                |revision| format!("Clear recorded migration progress for '{revision}'?"),
            );
            if !confirm_migration_action("progress clear", &prompt, out)? {
                return Ok(());
            }
            let cleared = {
                let _spin = out.spinner("Clearing migration progress...");
                crate::exec_cmd::run_with_cancel("migrate progress clear", async {
                    clear_migration_progress(
                        &parsed,
                        cfg.effective.graph_name.as_deref(),
                        cfg.effective.database.as_deref(),
                        explicit_dialect_override(&cfg, None).as_deref(),
                        revision.as_deref(),
                    )
                    .await
                    .map_err(|e| map_net_err("progress clear", e))
                })
                .await?
            };
            print_output(
                out,
                fmt,
                Ok(json!({
                    "cleared": cleared,
                    "revision": revision,
                })),
                || format!("Cleared {cleared} migration progress record(s).\n"),
            );
            Ok(())
        }
    }
}

fn print_output(
    out: &OutputWriter,
    format: OutputFormat,
    value: serde_json::Result<Value>,
    render_text: impl FnOnce() -> String,
) {
    match format {
        OutputFormat::Json => {
            out.json(&value.unwrap_or_else(|_| json!({})));
        }
        OutputFormat::Text => {
            out.stdout_str(&render_text());
        }
    }
}

fn render_status_text(st: &MigrationStatus) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "engine: {}", st.engine);
    let _ = writeln!(
        out,
        "current revision: {}",
        st.current_revision.as_deref().unwrap_or("(none)")
    );
    let _ = writeln!(
        out,
        "head revision: {}",
        st.head_revision.as_deref().unwrap_or("(none)")
    );
    let _ = writeln!(out, "applied ({}):", st.applied.len());
    for rev in &st.applied {
        let _ = writeln!(out, "  {} [{}]", rev.id, rev.checksum);
    }
    let _ = writeln!(out, "pending ({}):", st.pending.len());
    for id in &st.pending {
        let _ = writeln!(out, "  {id}");
    }
    if let Some(ref prog) = st.in_progress {
        let _ = writeln!(
            out,
            "in progress: {} ({}) step {}/{} [{}]",
            prog.revision_id, prog.direction, prog.completed_steps, prog.total_steps, prog.status
        );
    }
    if !st.checksum_errors.is_empty() {
        let _ = writeln!(out, "checksum errors ({}):", st.checksum_errors.len());
        for err in &st.checksum_errors {
            let _ = writeln!(out, "  {err}");
        }
    }
    if let Some(ref drift) = st.drift {
        let _ = write!(out, "\n{}", render_drift_text(drift));
    }
    out
}

fn render_plan_text(plan: &MigrationPlan) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "direction: {}", plan.direction);
    let _ = writeln!(out, "engine: {}", plan.engine);
    let _ = writeln!(
        out,
        "from: {}",
        plan.from_revision.as_deref().unwrap_or("base")
    );
    let _ = writeln!(out, "to: {}", plan.to_revision.as_deref().unwrap_or("base"));
    let _ = writeln!(out, "max safety: {}", plan.max_safety);
    if plan.allow_destructive {
        let _ = writeln!(out, "allow_destructive: true");
    }
    if plan.allow_unsupported {
        let _ = writeln!(out, "allow_unsupported: true");
    }
    let _ = writeln!(out, "plan hash: {}", plan.plan_hash);
    if !plan.graph_repair_ddl.is_empty() {
        let _ = writeln!(out, "graph repair (only if the property graph is missing):");
        for stmt in &plan.graph_repair_ddl {
            let _ = writeln!(out, "  {stmt}");
        }
    }
    let _ = writeln!(out, "revisions ({}):", plan.revisions.len());
    for rev in &plan.revisions {
        match rev.graph_mode {
            Some(mode) => {
                let _ = writeln!(out, "  {} [{}] graph: {}", rev.id, rev.checksum, mode);
            }
            None => {
                let _ = writeln!(out, "  {} [{}]", rev.id, rev.checksum);
            }
        }
        for step in &rev.steps {
            let _ = writeln!(
                out,
                "    step {} [{}]: {}",
                step.step_index, step.safety, step.description
            );
            if step.safety == StepSafety::Destructive {
                let digest = step_statements_digest(&step.statements);
                let _ = writeln!(
                    out,
                    "      approval: {}:{}:{}",
                    rev.id, step.step_index, digest
                );
            }
            for stmt in &step.statements {
                let _ = writeln!(out, "      {stmt}");
            }
            for warn in &step.warnings {
                let _ = writeln!(out, "      warning: {warn}");
            }
            for unsup in &step.unsupported {
                let _ = writeln!(out, "      unsupported: {unsup}");
            }
        }
    }
    out
}

fn render_apply_text(res: &MigrationApplyResult) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{} ({}, dry_run={}): {} revision(s), {} statement(s)",
        res.direction,
        res.engine,
        res.dry_run,
        res.applied_revisions.len(),
        res.executed_statements
    );
    let _ = writeln!(
        out,
        "current revision: {}",
        res.current_revision.as_deref().unwrap_or("base")
    );
    let _ = writeln!(out, "plan hash: {}", res.plan.plan_hash);
    if !res.revision_durations.is_empty() {
        let _ = writeln!(out, "revision durations:");
        for timing in &res.revision_durations {
            let _ = writeln!(out, "  {}: {}ms", timing.id, timing.duration_ms);
        }
    }
    if res.dry_run {
        let _ = write!(out, "\n{}", render_plan_text(&res.plan));
    }
    out
}

fn render_lint_text(report: &LintReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "valid: {}", report.valid);
    let _ = writeln!(out, "revisions: {}", report.revision_ids.len());
    let _ = writeln!(out, "head: {}", report.head.as_deref().unwrap_or("(none)"));
    let _ = writeln!(
        out,
        "voyager.sum: {}",
        if report.checksum_manifest_present {
            "verified"
        } else {
            "absent"
        }
    );
    for issue in &report.issues {
        let sev = match issue.severity {
            LintSeverity::Warning => "warning",
            LintSeverity::Error => "error",
        };
        let rev = issue.revision_id.as_deref().unwrap_or("-");
        let _ = writeln!(out, "  {sev} [{rev}] ({}): {}", issue.code, issue.message);
    }
    out
}

fn render_drift_text(report: &DriftReport) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "drift engine: {}", report.engine);
    let _ = writeln!(out, "has drift: {}", report.has_drift);
    let sections = [
        ("missing constraints", &report.missing_constraints),
        ("extra constraints", &report.extra_constraints),
        ("changed constraints", &report.changed_constraints),
        ("missing indexes", &report.missing_indexes),
        ("extra indexes", &report.extra_indexes),
        ("changed indexes", &report.changed_indexes),
        ("other changes", &report.other_changes),
        ("unsupported", &report.unsupported),
        ("unverifiable", &report.unverifiable),
    ];
    for (title, items) in sections {
        if !items.is_empty() {
            let _ = writeln!(out, "{title} ({}):", items.len());
            for item in items {
                let _ = writeln!(out, "  {}: {}", item.target, item.message);
            }
        }
    }
    out
}
