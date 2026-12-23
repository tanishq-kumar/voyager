//! `voyager init`, `voyager config`, and `voyager trust` CLI subcommands.

use std::fmt::Write as _;
use std::path::PathBuf;

use clap::{Args, Subcommand};
use serde_json::{Value, json};
use voyager_drivers::redact::redact_uri;
use voyager_ogm::config::{
    ConfigLoadOptions, InitProjectOptions, ResolvedVoyagerConfig, init_project,
    list_trusted_commands, load_project_config, revoke_schema_command,
    schema_command_trust_mismatch, trust_project_with_bindings,
};

use crate::OutputFormat;
use crate::connection::ConnectionArgs;
use crate::error::Failure;
use crate::output::OutputWriter;

#[derive(Args, Debug)]
pub(crate) struct InitArgs {
    /// Target directory for the generated configuration (defaults to current directory)
    #[arg(long, default_value = ".", value_name = "DIR")]
    pub(crate) dir: PathBuf,

    /// Write `[tool.voyager]` into `pyproject.toml` instead of creating `voyager.toml`
    #[arg(long)]
    pub(crate) pyproject: bool,

    /// Overwrite an existing configuration file
    #[arg(long)]
    pub(crate) force: bool,

    /// Project name (defaults to the target directory name)
    #[arg(long)]
    pub(crate) name: Option<String>,

    /// Default query dialect (`cypher`, `cypher_25`, `falkordb`, `age`, `iso_gql`, `sql_pgq`, `duck_pgq`)
    #[arg(long, default_value = "cypher")]
    pub(crate) dialect: String,

    /// Default migrations directory
    #[arg(long, default_value = "migrations", value_name = "DIR")]
    pub(crate) migrations_dir: String,

    /// Output format (overrides `[ui] format`)
    #[arg(short, long, value_enum)]
    pub(crate) format: Option<OutputFormat>,
}

#[derive(Args, Debug)]
pub(crate) struct ConfigArgs {
    #[command(subcommand)]
    pub(crate) action: ConfigCommands,
}

#[derive(Subcommand, Debug)]
pub(crate) enum ConfigCommands {
    /// Print the resolved configuration across all layers with secrets redacted
    #[command(after_help = crate::EXIT_HELP)]
    Show {
        #[command(flatten)]
        connection: ConnectionArgs,

        /// Directory to start upward project discovery from (defaults to current directory)
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,

        /// Output format (overrides the target project's `[ui] format`)
        #[arg(short, long, value_enum)]
        format: Option<OutputFormat>,
    },
}

impl ConfigArgs {
    pub(crate) fn label(&self) -> &'static str {
        match &self.action {
            ConfigCommands::Show { .. } => "config show",
        }
    }

    pub(crate) fn output_format(&self) -> Option<OutputFormat> {
        match &self.action {
            ConfigCommands::Show { format, .. } => *format,
        }
    }
}

#[derive(Args, Debug)]
pub(crate) struct TrustArgs {
    /// Project directory to inspect or trust (defaults to current directory)
    #[arg(long, value_name = "DIR")]
    pub(crate) dir: Option<PathBuf>,

    /// Remove trust for this project's `schema_command` and committed `password_env` variables
    #[arg(long, conflicts_with = "list")]
    pub(crate) revoke: bool,

    /// List all trusted project entries
    #[arg(long)]
    pub(crate) list: bool,

    /// Output format (overrides the target project's `[ui] format`; for `--list`, the current directory's)
    #[arg(short, long, value_enum)]
    pub(crate) format: Option<OutputFormat>,
}

pub(crate) fn map_config_err(command: &str, err: voyager_ogm::Error) -> Failure {
    // The shared atomic writer refuses an unusable target with one of these I/O kinds (a
    // read-only file reports `PermissionDenied`); report them as path failures like `fmt`,
    // `exec -o` and `migrate` do.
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
    Failure::new(code, err.to_string()).with_command(command)
}

/// Names a project after the target directory, resolving `.` to the current directory.
fn project_name_for_dir(dir: &std::path::Path) -> Option<String> {
    std::path::absolute(dir)
        .ok()
        .and_then(|absolute| absolute.file_name().map(|name| name.to_owned()))
        .and_then(|name| name.to_str().map(str::to_string))
        .filter(|name| !name.is_empty())
}

pub(crate) fn run_init(args: InitArgs, out: &OutputWriter) -> Result<(), Failure> {
    args.dialect
        .parse::<voyager_ogm::Dialect>()
        .map_err(|error| {
            Failure::new(voyager_ogm::ErrorCode::InvalidInput, error.to_string())
                .with_command("init")
                .with_context("dialect", Value::String(args.dialect.clone()))
        })?;
    let fmt = args.format.unwrap_or(out.settings().format);
    let mut force = args.force;
    if !force {
        let target = if args.pyproject {
            args.dir.join("pyproject.toml")
        } else {
            args.dir.join("voyager.toml")
        };
        let has_existing_config = if args.pyproject {
            target.is_file()
                && std::fs::read_to_string(&target).is_ok_and(|s| s.contains("[tool.voyager"))
        } else {
            target.is_file()
        };
        if has_existing_config
            && !out
                .confirm(&format!("Overwrite existing {}?", target.display()))
                .map_err(|failure| failure.with_default_command("init"))?
        {
            out.cancelled();
            return Ok(());
        }
        if has_existing_config {
            force = true;
        }
    }
    let name = args.name.or_else(|| project_name_for_dir(&args.dir));
    let opts = InitProjectOptions {
        dir: args.dir,
        pyproject: args.pyproject,
        force,
        name,
        dialect: args.dialect,
        migrations_dir: args.migrations_dir,
    };
    let created = init_project(&opts).map_err(|err| map_config_err("init", err))?;
    match fmt {
        OutputFormat::Json => {
            let payload = json!({
                "created": created,
                "pyproject": args.pyproject,
            });
            out.json(&payload);
        }
        OutputFormat::Text => {
            out.stdout_line(&format!("Created {}", created.display()));
            out.stdout_line(
                "Tip: keep local secrets in `.voyager.local.toml` and add it to `.gitignore`.",
            );
        }
    }
    Ok(())
}

pub(crate) fn run_config(
    args: ConfigArgs,
    env_file: Option<PathBuf>,
    out: &OutputWriter,
) -> Result<(), Failure> {
    match args.action {
        ConfigCommands::Show {
            connection,
            dir,
            format,
        } => {
            let mut resolved = crate::connection::resolve_config_with(
                "config show",
                &connection,
                env_file,
                ConfigLoadOptions {
                    start_dir: dir,
                    allow_outside_committed_paths: true,
                    ..ConfigLoadOptions::default()
                },
                out,
            )?;
            let emitted_warnings = resolved.warnings.len();

            let mut stale_reason: Option<String> = None;
            if resolved.project.schema_command_trusted
                && let (Some(root), Some(cmd)) = (
                    resolved.project_root.as_deref(),
                    resolved.project.schema_command.as_deref(),
                )
            {
                match schema_command_trust_mismatch(root, cmd, None) {
                    Ok(None) => {}
                    Ok(Some(changed)) => {
                        resolved.project.schema_command_trusted = false;
                        resolved.warnings.push(format!(
                            "Trust record for [project] schema_command is stale ({changed}); run `voyager trust`"
                        ));
                        stale_reason = Some(changed);
                    }
                    Err(err) => {
                        resolved.project.schema_command_trusted = false;
                        resolved.warnings.push(format!(
                            "Trust record for [project] schema_command could not be verified ({err}); run `voyager trust`"
                        ));
                        stale_reason = Some("unverified".to_string());
                    }
                }
            }

            let fmt = format.unwrap_or(out.settings().format);
            for warning in &resolved.warnings[emitted_warnings..] {
                out.warn(warning);
            }

            let redacted = resolved.redacted(redact_uri);
            match fmt {
                OutputFormat::Json => {
                    let mut payload = serde_json::to_value(&redacted).unwrap_or_else(|_| json!({}));
                    // The resolved config serialises warnings as plain strings; the shared
                    // writer emits one `{code?, severity, message}` shape, so drop the raw
                    // list and let `out.json` add the converted warnings.
                    if let Some(document) = payload.as_object_mut() {
                        document.remove("warnings");
                        if let Some(uri) = redacted.effective.uri.as_deref()
                            && let Ok(parsed) = voyager_drivers::ParsedUri::parse(uri)
                        {
                            // `config show` never handshakes, so the server product is
                            // unknown; report it as null instead of guessing from the
                            // wire protocol.
                            document.insert("engine".to_string(), Value::Null);
                            document.insert(
                                "protocol".to_string(),
                                Value::String(
                                    crate::exec_cmd::protocol_label(parsed.protocol).to_string(),
                                ),
                            );
                        }
                        if let Some(proj) =
                            document.get_mut("project").and_then(|v| v.as_object_mut())
                            && redacted.project.schema_command.is_some()
                        {
                            let status = if stale_reason.is_some() {
                                "stale"
                            } else if redacted.project.schema_command_trusted {
                                "trusted"
                            } else {
                                "untrusted"
                            };
                            proj.insert(
                                "schema_command_trust_status".to_string(),
                                Value::String(status.to_string()),
                            );
                            if let Some(reason) = &stale_reason {
                                proj.insert(
                                    "schema_command_stale_inputs".to_string(),
                                    Value::String(reason.clone()),
                                );
                            }
                        }
                    }
                    out.json(&payload);
                }
                OutputFormat::Text => {
                    out.stdout_str(&render_config_text(&redacted, stale_reason.as_deref()));
                }
            }
            Ok(())
        }
    }
}

pub(crate) fn run_trust(
    args: TrustArgs,
    env_file: Option<PathBuf>,
    out: &OutputWriter,
) -> Result<(), Failure> {
    let fmt = args.format.unwrap_or(out.settings().format);
    if args.list {
        let entries = list_trusted_commands(None).map_err(|err| map_config_err("trust", err))?;
        let redacted_entries: Vec<_> = entries
            .iter()
            .map(|e| {
                json!({
                    "project_root": e.project_root,
                    "command": voyager_ogm::config::redact_command(&e.command),
                    "sha256": e.sha256,
                    "password_env": e.allowed_env,
                })
            })
            .collect();
        match fmt {
            OutputFormat::Json => {
                out.json(&json!({ "trusted": redacted_entries }));
            }
            OutputFormat::Text => {
                if entries.is_empty() {
                    out.stdout_line("No trusted projects.");
                } else {
                    let rows: Vec<Vec<String>> = entries
                        .iter()
                        .map(|entry| {
                            vec![
                                entry.project_root.clone(),
                                voyager_ogm::config::redact_command(&entry.command),
                                entry.sha256.clone(),
                            ]
                        })
                        .collect();
                    if out.settings().stdout_tty {
                        out.table(&["Project Root", "Command", "SHA-256"], &rows);
                    } else {
                        for row in &rows {
                            out.stdout_line(&format!("{}  {}  [{}]", row[0], row[1], row[2]));
                        }
                    }
                }
            }
        }
        return Ok(());
    }

    let resolved = load_project_config(&ConfigLoadOptions {
        start_dir: args.dir.clone(),
        env_file,
        allow_untrusted_committed_env: true,
        allow_outside_committed_paths: true,
        ..ConfigLoadOptions::default()
    })
    .map_err(|err| map_config_err("trust", err))?;
    for warning in &resolved.warnings {
        out.warn(warning);
    }

    let root = resolved
        .project_root
        .clone()
        .or(args.dir)
        .unwrap_or_else(|| PathBuf::from("."));

    if args.revoke {
        let removed =
            revoke_schema_command(&root, None).map_err(|err| map_config_err("trust", err))?;
        match fmt {
            OutputFormat::Json => {
                out.json(&json!({
                    "project_root": root,
                    "revoked": removed,
                }));
            }
            OutputFormat::Text => {
                if removed {
                    out.stdout_line(&format!("Revoked trust for {}", root.display()));
                } else {
                    out.stdout_line(&format!("No trust entry found for {}", root.display()));
                }
            }
        }
        return Ok(());
    }

    let command = resolved.project.schema_command.clone();
    if command.is_none() && resolved.committed_password_env.is_empty() {
        return Err(map_config_err(
            "trust",
            voyager_ogm::Error::ConfigError(
                "No [project] schema_command or committed password_env is configured in this project"
                    .to_string(),
            ),
        ));
    }

    let prompt = match command.as_deref() {
        Some(cmd) => format!(
            "Trust schema_command '{}' for {}?",
            voyager_ogm::config::redact_command(cmd),
            root.display()
        ),
        None => format!(
            "Allow committed password_env ({}) for {}?",
            resolved.committed_password_env.join(", "),
            root.display()
        ),
    };
    if !out
        .confirm(&prompt)
        .map_err(|failure| failure.with_default_command("trust"))?
    {
        out.cancelled();
        return Ok(());
    }

    let store_path = trust_project_with_bindings(
        &root,
        command.as_deref(),
        &resolved.committed_env_bindings,
        None,
    )
    .map_err(|err| map_config_err("trust", err))?;
    let redacted_cmd = command
        .as_deref()
        .map(voyager_ogm::config::redact_command)
        .unwrap_or_default();
    match fmt {
        OutputFormat::Json => {
            out.json(&json!({
                "project_root": root,
                "command": redacted_cmd,
                "password_env": resolved.committed_password_env,
                "trusted": true,
                "trust_store": store_path,
            }));
        }
        OutputFormat::Text => {
            if command.is_some() {
                out.stdout_line(&format!(
                    "Trusted schema_command '{}' for {} (stored in {})",
                    redacted_cmd,
                    root.display(),
                    store_path.display()
                ));
            } else {
                out.stdout_line(&format!(
                    "Trusted committed credentials for {} (stored in {})",
                    root.display(),
                    store_path.display()
                ));
            }
            if !resolved.committed_password_env.is_empty() {
                out.stdout_line(&format!(
                    "Allowed committed password_env: {}",
                    resolved.committed_password_env.join(", ")
                ));
            }
        }
    }
    Ok(())
}

fn render_config_text(cfg: &ResolvedVoyagerConfig, stale_reason: Option<&str>) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "project root: {}",
        cfg.project_root
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(none)".to_string())
    );
    let _ = writeln!(
        out,
        "active profile: {}",
        cfg.active_profile.as_deref().unwrap_or("(none)")
    );
    let _ = writeln!(out, "sources:");
    let _ = writeln!(
        out,
        "  user: {}",
        cfg.sources
            .user_config
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(none)".to_string())
    );
    let _ = writeln!(
        out,
        "  project: {}",
        cfg.sources
            .project_config
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(none)".to_string())
    );
    let _ = writeln!(
        out,
        "  local: {}",
        cfg.sources
            .local_config
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| "(none)".to_string())
    );
    if let Some(env_file) = &cfg.sources.env_file {
        let _ = writeln!(out, "  env_file: {}", env_file.display());
    }

    let _ = writeln!(out, "\n[project]");
    if let Some(name) = &cfg.project.name {
        let _ = writeln!(out, "  name = {name:?}");
    }
    if let Some(dp) = &cfg.project.default_profile {
        let _ = writeln!(out, "  default_profile = {dp:?}");
    }
    if let Some(cmd) = &cfg.project.schema_command {
        if let Some(reason) = stale_reason {
            let _ = writeln!(
                out,
                "  schema_command = {cmd:?} (trusted = false, stale: {reason})"
            );
        } else {
            let _ = writeln!(
                out,
                "  schema_command = {cmd:?} (trusted = {})",
                cfg.project.schema_command_trusted
            );
        }
    }

    let _ = writeln!(out, "\n[migrations]");
    let _ = writeln!(out, "  directory = {:?}", cfg.migrations.directory);
    if let Some(sum) = &cfg.migrations.sum_file {
        let _ = writeln!(out, "  sum_file = {sum:?}");
    }
    if let Some(target) = &cfg.migrations.default_target {
        let _ = writeln!(out, "  default_target = {target:?}");
    }
    let _ = writeln!(
        out,
        "  lock_ttl_seconds = {}",
        cfg.migrations.lock_ttl_seconds
    );

    let _ = writeln!(out, "\n[defaults]");
    let _ = writeln!(out, "  dialect = {:?}", cfg.defaults.dialect);
    let _ = writeln!(out, "  limit = {}", cfg.defaults.limit);
    let _ = writeln!(out, "  optimize = {}", cfg.defaults.optimize);
    let _ = writeln!(
        out,
        "  optimization_level = {:?}",
        cfg.defaults.optimization_level
    );

    let _ = writeln!(out, "\n[ui]");
    let _ = writeln!(out, "  color = {}", cfg.ui.color);
    let _ = writeln!(out, "  format = {:?}", cfg.ui.format);

    let _ = writeln!(out, "\n[shell]");
    let _ = writeln!(out, "  auto_refresh = {}", cfg.shell.auto_refresh);
    let _ = writeln!(out, "  datatypes = {}", cfg.shell.datatypes);

    if cfg.codegen.output_dir.is_some()
        || cfg.codegen.language.is_some()
        || cfg.codegen.target.is_some()
    {
        let _ = writeln!(out, "\n[codegen]");
        if let Some(dir) = &cfg.codegen.output_dir {
            let _ = writeln!(out, "  output_dir = {dir:?}");
        }
        if let Some(lang) = &cfg.codegen.language {
            let _ = writeln!(out, "  language = {lang:?}");
        }
        if let Some(target) = &cfg.codegen.target {
            let _ = writeln!(out, "  target = {target:?}");
        }
    }

    let _ = writeln!(out, "\n[effective]");
    let _ = writeln!(
        out,
        "  uri = {}",
        cfg.effective.uri.as_deref().unwrap_or("(none)")
    );
    let _ = writeln!(out, "  dialect = {:?}", cfg.effective.dialect);
    let _ = writeln!(out, "  read_only = {}", cfg.effective.read_only);
    let _ = writeln!(out, "  protected = {}", cfg.effective.protected);
    let _ = writeln!(
        out,
        "  allow_destructive = {}",
        cfg.effective.allow_destructive
    );

    if !cfg.profiles.is_empty() {
        let _ = writeln!(out, "\nprofiles ({}):", cfg.profiles.len());
        for (name, p) in &cfg.profiles {
            let _ = writeln!(out, "  [profiles.{name}]");
            if let Some(uri) = &p.uri {
                let _ = writeln!(out, "    uri = {uri:?}");
            }
            if let Some(user) = &p.username {
                let _ = writeln!(out, "    username = {user:?}");
            }
            if let Some(pe) = &p.password_env {
                let _ = writeln!(out, "    password_env = {pe:?}");
            }
            if let Some(pw) = &p.password {
                let _ = writeln!(out, "    password = {pw:?}");
            }
            if let Some(d) = &p.dialect {
                let _ = writeln!(out, "    dialect = {d:?}");
            }
            let _ = writeln!(
                out,
                "    read_only = {}, protected = {}, allow_destructive = {}",
                p.read_only, p.protected, p.allow_destructive
            );
        }
    }

    out
}
