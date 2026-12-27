//! Shared connection resolution for every networked CLI command.
//!
//! One module decides the active profile, connection URI, database, graph name,
//! dialect (including inference from the URI scheme), credentials, and
//! `--env-file` values. The precedence order is:
//!
//! `CLI flag > environment variable > project config > profile default`
//!
//! with the file layers `.voyager.local.toml > voyager.toml / pyproject.toml >
//! user config` merged first by [`voyager_ogm::config::load_project_config`].

use std::path::PathBuf;

use clap::Args;
use voyager_drivers::Auth;
use voyager_drivers::uri::{DatabaseProtocol, ParsedUri};
use voyager_ogm::config::{ConfigLoadOptions, ResolvedVoyagerConfig, load_project_config};

use crate::config_cmd::map_config_err;
use crate::error::Failure;
use crate::output::OutputWriter;

/// Shared `-p/--profile` argument.
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct ProfileArg {
    /// Named configuration profile from voyager.toml / pyproject.toml
    #[arg(short = 'p', long, value_name = "PROFILE")]
    pub(crate) profile: Option<String>,
}

/// Connection flags accepted by every networked command.
#[derive(Args, Debug, Clone, Default)]
pub(crate) struct ConnectionArgs {
    #[command(flatten)]
    pub(crate) profile: ProfileArg,

    /// Connection URI (bolt://, neo4j://, postgresql://, age://, redis://, falkordb://)
    #[arg(long, value_name = "URI")]
    pub(crate) uri: Option<String>,

    /// Target database name (overrides the URI path and profile database)
    #[arg(long, value_name = "NAME")]
    pub(crate) database: Option<String>,

    /// Target graph name (FalkorDB, PostgreSQL SQL/PGQ, Apache AGE)
    #[arg(long, value_name = "NAME")]
    pub(crate) graph_name: Option<String>,

    /// Target dialect override (overrides profile and VOYAGER_DIALECT)
    #[arg(long, value_name = "DIALECT")]
    pub(crate) dialect: Option<String>,

    /// Username (overrides URI userinfo and profile username)
    #[arg(long, value_name = "USER")]
    pub(crate) username: Option<String>,

    /// Environment variable holding the password (never pass a password on the command line)
    #[arg(long, value_name = "VAR")]
    pub(crate) password_env: Option<String>,
}

/// Where the effective connection URI came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UriSource {
    /// `--uri` on the command line.
    Flag,
    /// The active profile's `uri`.
    Profile,
    /// `VOYAGER_URI` in the process environment.
    Env,
    /// `VOYAGER_URI` in the `--env-file`.
    EnvFile,
}

impl UriSource {
    /// Lowercase label used in `doctor` output.
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Flag => "flag",
            Self::Profile => "profile",
            Self::Env => "env",
            Self::EnvFile => "env_file",
        }
    }
}

/// A resolved connection plus the configuration it came from.
pub(crate) struct ConnectionTarget {
    pub(crate) cfg: ResolvedVoyagerConfig,
    pub(crate) parsed: ParsedUri,
    pub(crate) uri_source: UriSource,
    pub(crate) effective_dialect: String,
}

fn trimmed(value: &Option<String>) -> Option<String> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

impl ConnectionArgs {
    pub(crate) fn apply_to(&self, options: &mut ConfigLoadOptions) {
        options.profile = self.profile.profile.clone();
        options.uri = self.uri.clone();
        options.dialect = trimmed(&self.dialect);
        options.username = self.username.clone();
        options.password_env = self.password_env.clone();
        options.graph_name = trimmed(&self.graph_name);
        options.database = trimmed(&self.database);
    }
}

/// Loads project configuration with the shared connection flags applied.
///
/// `options` carries command-specific settings such as `migrations_dir` and
/// guardrail overrides; its connection fields are replaced by `args` so every
/// command has the same precedence.
pub(crate) fn resolve_config_with(
    command: &str,
    args: &ConnectionArgs,
    env_file: Option<PathBuf>,
    options: ConfigLoadOptions,
    out: &OutputWriter,
) -> Result<ResolvedVoyagerConfig, Failure> {
    resolve_config_with_inference(command, args, env_file, options, true, out)
}

/// Loads project configuration, optionally applying protocol dialect inference.
///
/// Offline commands such as `migrate lint` pass `infer_dialect = false` so a
/// configured URI does not silently change the dialect being linted.
pub(crate) fn resolve_config_with_inference(
    command: &str,
    args: &ConnectionArgs,
    env_file: Option<PathBuf>,
    mut options: ConfigLoadOptions,
    infer_dialect: bool,
    out: &OutputWriter,
) -> Result<ResolvedVoyagerConfig, Failure> {
    options.env_file = env_file;
    args.apply_to(&mut options);
    let mut cfg = load_project_config(&options).map_err(|error| map_config_err(command, error))?;
    for warning in &cfg.warnings {
        out.warn(warning);
    }
    let defaults_dialect_explicit =
        cfg.defaults_dialect_explicit && !cfg.defaults.dialect.trim().is_empty();
    cfg.defaults_dialect_explicit = defaults_dialect_explicit;
    normalize_effective_settings(&mut cfg);
    if infer_dialect {
        apply_protocol_dialect(args, &mut cfg, defaults_dialect_explicit);
    }
    apply_uri_derived_settings(command, &mut cfg, out)?;
    validate_dialect(command, &cfg.effective.dialect)?;
    Ok(cfg)
}

/// Loads project configuration with the default connection options.
pub(crate) fn resolve_config(
    command: &str,
    args: &ConnectionArgs,
    env_file: Option<PathBuf>,
    out: &OutputWriter,
) -> Result<ResolvedVoyagerConfig, Failure> {
    resolve_config_with(command, args, env_file, ConfigLoadOptions::default(), out)
}

fn clean_value(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn normalize_effective_settings(cfg: &mut ResolvedVoyagerConfig) {
    cfg.effective.dialect = cfg.effective.dialect.trim().to_string();
    cfg.effective.database = clean_value(cfg.effective.database.take());
    cfg.effective.graph_name = clean_value(cfg.effective.graph_name.take());
    cfg.defaults.dialect = cfg.defaults.dialect.trim().to_string();
    if cfg.defaults.dialect.is_empty() {
        cfg.defaults.dialect = "cypher".to_string();
    }
    if cfg.effective.dialect.is_empty() {
        cfg.effective.dialect = cfg.defaults.dialect.clone();
    }
}

/// Applies the protocol-inferred dialect when no explicit dialect source is set.
fn apply_protocol_dialect(
    args: &ConnectionArgs,
    cfg: &mut ResolvedVoyagerConfig,
    defaults_dialect_explicit: bool,
) {
    if args
        .dialect
        .as_deref()
        .is_some_and(|value| !value.trim().is_empty())
    {
        return;
    }
    if cfg
        .lookup_env("VOYAGER_DIALECT")
        .is_some_and(|value| !value.trim().is_empty())
    {
        return;
    }
    if cfg
        .active_profile
        .as_ref()
        .and_then(|name| cfg.profiles.get(name))
        .and_then(|profile| profile.dialect.as_deref())
        .is_some_and(|value| !value.trim().is_empty())
    {
        return;
    }
    // An explicitly configured `[defaults] dialect` (including `cypher`) wins over
    // protocol inference; only a completely unset default is inferred.
    if defaults_dialect_explicit {
        return;
    }
    let Some(uri) = cfg.effective.uri.as_deref() else {
        return;
    };
    let Ok(parsed) = ParsedUri::parse(uri) else {
        return;
    };
    let inferred = match parsed.protocol {
        DatabaseProtocol::Bolt => "cypher",
        DatabaseProtocol::Postgres if parsed.uses_age() => "age",
        DatabaseProtocol::Postgres => "sql_pgq",
        DatabaseProtocol::Redis => "falkordb",
        DatabaseProtocol::DuckDb => "duck_pgq",
        _ => return,
    };
    cfg.effective.dialect = inferred.to_string();
}

fn parse_uri_for_command(command: &str, uri: &str) -> Result<ParsedUri, Failure> {
    ParsedUri::parse(uri)
        .map_err(|error| Failure::new(error.code(), error.to_string()).with_command(command))
}

/// Validates the effective dialect once for every command that resolves a target.
fn validate_dialect(command: &str, raw: &str) -> Result<(), Failure> {
    let value = raw.trim();
    if value.is_empty() {
        return Ok(());
    }
    if value.parse::<voyager_ogm::Dialect>().is_ok() {
        return Ok(());
    }
    // Offline migration planning and linting also accept the engine-target
    // spellings they have always documented (`postgres_pgq`, `neo4j_community`, ..., plus deprecated `postgres19`).
    if matches!(command, "migrate plan" | "migrate lint")
        && voyager_ogm::schema_diff::EngineTarget::parse(value, None).is_ok()
    {
        return Ok(());
    }
    let error = value
        .parse::<voyager_ogm::Dialect>()
        .expect_err("the dialect was just rejected");
    Err(Failure::new(
        voyager_ogm::ErrorCode::InvalidInput,
        format!("unknown dialect '{value}'; {error}"),
    )
    .with_command(command))
}

/// Populates the effective database and graph name from the resolved URI so every
/// reporting and executing command sees the same target.
fn apply_uri_derived_settings(
    command: &str,
    cfg: &mut ResolvedVoyagerConfig,
    out: &OutputWriter,
) -> Result<(), Failure> {
    let Some(uri) = cfg.effective.uri.as_deref() else {
        return Ok(());
    };
    let parsed = parse_uri_for_command(command, uri)?;
    let explicit_database = cfg.effective.database.clone();
    let explicit_graph = cfg.effective.graph_name.clone();
    match parsed.protocol {
        DatabaseProtocol::Redis => {
            let uri_graph = parsed
                .params
                .get("graph")
                .or_else(|| parsed.params.get("graph_name"))
                .cloned()
                .or_else(|| parsed.database.clone());
            let graph = explicit_graph
                .clone()
                .or_else(|| uri_graph.clone())
                .or_else(|| explicit_database.clone());
            if explicit_graph.is_none() && uri_graph.is_none() && explicit_database.is_some() {
                out.warn(
                    "on Redis/FalkorDB, --database is used as the graph name; pass --graph-name to select the graph explicitly",
                );
            }
            cfg.effective.graph_name = graph.clone();
            // On Redis/FalkorDB the graph is the database, so both fields report it.
            cfg.effective.database = graph;
        }
        DatabaseProtocol::Postgres => {
            let uri_graph = parsed
                .params
                .get("graph")
                .or_else(|| parsed.params.get("graph_name"))
                .cloned();
            cfg.effective.graph_name = explicit_graph.or(uri_graph);
            cfg.effective.database = explicit_database.or(parsed.database);
        }
        _ => {
            cfg.effective.database = explicit_database.or(parsed.database);
            if cfg.effective.graph_name.is_none() {
                cfg.effective.graph_name = parsed
                    .params
                    .get("graph")
                    .or_else(|| parsed.params.get("graph_name"))
                    .cloned();
            }
        }
    }
    Ok(())
}

/// Parses the resolved URI and applies credentials, graph and database overrides.
pub(crate) fn target_uri_for_cfg(
    command: &str,
    cfg: &ResolvedVoyagerConfig,
) -> Result<(ParsedUri, UriSource), Failure> {
    let uri = cfg.effective.uri.as_deref().ok_or_else(|| {
        Failure::new(
            voyager_ogm::ErrorCode::InvalidInput,
            "no connection URI provided: pass --uri, set VOYAGER_URI, or configure a profile",
        )
        .with_command(command)
    })?;
    let mut parsed = connection_uri_with_config(command, uri, cfg)?;
    match parsed.protocol {
        DatabaseProtocol::Redis => {
            if let Some(graph) = &cfg.effective.graph_name {
                parsed.params.insert("graph".to_string(), graph.clone());
                parsed.database = Some(graph.clone());
            } else if let Some(database) = &cfg.effective.database {
                parsed.database = Some(database.clone());
            }
        }
        DatabaseProtocol::Postgres => {
            if let Some(database) = &cfg.effective.database {
                parsed.database = Some(database.clone());
            }
            if let Some(graph) = &cfg.effective.graph_name {
                parsed.params.insert("graph".to_string(), graph.clone());
            }
        }
        _ => {
            if let Some(database) = &cfg.effective.database {
                parsed.database = Some(database.clone());
            }
        }
    }
    if parsed.protocol == DatabaseProtocol::Postgres
        && cfg.effective.dialect.eq_ignore_ascii_case("age")
    {
        parsed
            .params
            .insert("dialect".to_string(), "age".to_string());
    }
    Ok((parsed, uri_source(cfg)))
}

fn uri_source(cfg: &ResolvedVoyagerConfig) -> UriSource {
    if cfg.effective.uri_from_profile {
        return UriSource::Profile;
    }
    let effective = cfg.effective.uri.as_deref().unwrap_or_default();
    if std::env::var("VOYAGER_URI")
        .ok()
        .is_some_and(|value| !value.trim().is_empty() && value == effective)
    {
        UriSource::Env
    } else {
        UriSource::EnvFile
    }
}

/// Parses `uri` and applies credentials resolved from CLI flags, env / `--env-file`, and config.
pub(crate) fn connection_uri_with_config(
    command: &str,
    uri: &str,
    cfg: &ResolvedVoyagerConfig,
) -> Result<ParsedUri, Failure> {
    let mut parsed = parse_uri_for_command(command, uri)?;
    let password = match &cfg.effective.password_env {
        Some(variable) => Some(cfg.lookup_env(variable).ok_or_else(|| {
            Failure::new(
                voyager_ogm::ErrorCode::MissingCredentials,
                format!("environment variable '{variable}' is not set (--password-env)"),
            )
            .with_command(command)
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

/// Applies explicit or URI credentials to a parsed connection.
pub(crate) fn apply_credentials(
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
            return Err(Failure::new(
                voyager_ogm::ErrorCode::MissingCredentials,
                "a password needs a username; put the username in the URI or pass --username",
            )
            .with_command(command));
        }
        return match parsed.protocol {
            // PostgreSQL has no anonymous login: the startup message must name a role.
            DatabaseProtocol::Postgres => Err(Failure::new(
                voyager_ogm::ErrorCode::MissingCredentials,
                "PostgreSQL requires a username; put it in the URI (for example postgresql://user@host:5432/database) or pass --username",
            )
            .with_command(command)),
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
            .map_err(|error| Failure::new(error.code(), error.to_string()).with_command(command))?;
    Ok(())
}

/// Resolves a required connection target from shared flags and project config.
pub(crate) fn resolve_connection(
    command: &str,
    args: &ConnectionArgs,
    env_file: Option<PathBuf>,
    out: &OutputWriter,
) -> Result<ConnectionTarget, Failure> {
    let cfg = resolve_config(command, args, env_file, out)?;
    let mut target = target_from_cfg(command, cfg)?;
    if args.uri.is_some() {
        target.uri_source = UriSource::Flag;
    }
    Ok(target)
}

/// Resolves an optional connection target; `None` when no URI is configured.
pub(crate) fn resolve_optional_connection(
    command: &str,
    args: &ConnectionArgs,
    env_file: Option<PathBuf>,
    out: &OutputWriter,
) -> Result<Option<ConnectionTarget>, Failure> {
    resolve_optional_connection_with(command, args, env_file, ConfigLoadOptions::default(), out)
}

/// Like [`resolve_optional_connection`], with command-specific config options.
pub(crate) fn resolve_optional_connection_with(
    command: &str,
    args: &ConnectionArgs,
    env_file: Option<PathBuf>,
    options: ConfigLoadOptions,
    out: &OutputWriter,
) -> Result<Option<ConnectionTarget>, Failure> {
    let cfg = resolve_config_with(command, args, env_file, options, out)?;
    if cfg.effective.uri.is_none() {
        return Ok(None);
    }
    let mut target = target_from_cfg(command, cfg)?;
    if args.uri.is_some() {
        target.uri_source = UriSource::Flag;
    }
    Ok(Some(target))
}

fn target_from_cfg(command: &str, cfg: ResolvedVoyagerConfig) -> Result<ConnectionTarget, Failure> {
    let (parsed, uri_source) = target_uri_for_cfg(command, &cfg)?;
    let effective_dialect = cfg.effective.dialect.clone();
    Ok(ConnectionTarget {
        cfg,
        parsed,
        uri_source,
        effective_dialect,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn isolated_options(uri: Option<&str>) -> ConfigLoadOptions {
        ConfigLoadOptions::new()
            .with_start_dir(Some(
                std::env::temp_dir().join("voyager-connection-unit-no-project"),
            ))
            .with_env_overrides(BTreeMap::new())
            .with_ignore_process_env(true)
            .with_uri(uri.map(str::to_string))
    }

    fn args_with(uri: Option<&str>) -> ConnectionArgs {
        ConnectionArgs {
            uri: uri.map(str::to_string),
            ..ConnectionArgs::default()
        }
    }

    fn test_out() -> OutputWriter {
        OutputWriter::new(crate::output::OutputSettings::resolve(
            crate::OutputFormat::Text,
            crate::output::ColorChoice::Never,
            true,
            false,
            true,
            None,
        ))
    }

    struct TempProjectDir(std::path::PathBuf);

    impl TempProjectDir {
        fn new(name: &str) -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};

            static SEQ: AtomicU64 = AtomicU64::new(0);
            let id = SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "voyager-connection-unit-{name}-{}-{id}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp project");
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for TempProjectDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn options_for(
        dir: &std::path::Path,
        user_config: Option<&std::path::Path>,
        uri: Option<&str>,
    ) -> ConfigLoadOptions {
        ConfigLoadOptions::new()
            .with_start_dir(Some(dir.to_path_buf()))
            .with_user_config_path(Some(
                user_config
                    .map(std::path::Path::to_path_buf)
                    .unwrap_or_else(|| dir.join("missing-user.toml")),
            ))
            .with_trust_file_path(Some(dir.join("trusted.toml")))
            .with_ignore_process_env(true)
            .with_uri(uri.map(str::to_string))
    }

    fn resolve_with_options(
        dir: &std::path::Path,
        user_config: Option<&std::path::Path>,
        uri: &str,
    ) -> ResolvedVoyagerConfig {
        resolve_config_with(
            "exec",
            &args_with(Some(uri)),
            None,
            options_for(dir, user_config, Some(uri)),
            &test_out(),
        )
        .expect("resolve config")
    }

    #[test]
    fn explicit_cypher_default_in_local_config_keeps_cypher_for_postgres() {
        let project = TempProjectDir::new("explicit-local-cypher");
        std::fs::write(
            project.path().join(".voyager.local.toml"),
            "[defaults]\ndialect = \"cypher\"\n",
        )
        .expect("write local config");
        let uri = "postgresql://u:p@localhost:5432/graph";
        let cfg = resolve_with_options(project.path(), None, uri);
        assert!(cfg.defaults_dialect_explicit);
        assert_eq!(cfg.effective.dialect, "cypher");
    }

    #[test]
    fn unset_default_infers_sql_pgq_for_postgres() {
        let project = TempProjectDir::new("unset-default");
        let uri = "postgresql://u:p@localhost:5432/graph";
        let cfg = resolve_with_options(project.path(), None, uri);
        assert!(!cfg.defaults_dialect_explicit);
        assert_eq!(cfg.effective.dialect, "sql_pgq");
    }

    #[test]
    fn offline_commands_do_not_infer_a_dialect_from_the_profile_uri() {
        let project = TempProjectDir::new("offline-no-inference");
        std::fs::write(
            project.path().join("voyager.toml"),
            "[profiles.pg]\nuri = \"postgresql://u@localhost:5432/graph\"\n",
        )
        .expect("write project config");
        let args = ConnectionArgs {
            profile: ProfileArg {
                profile: Some("pg".to_string()),
            },
            ..ConnectionArgs::default()
        };
        let out = test_out();
        let options = options_for(project.path(), None, None);
        let offline = resolve_config_with_inference(
            "migrate lint",
            &args,
            None,
            options.clone(),
            false,
            &out,
        )
        .expect("offline config");
        assert_eq!(offline.effective.dialect, "cypher");
        let connected = resolve_config_with_inference("exec", &args, None, options, true, &out)
            .expect("connected config");
        assert_eq!(connected.effective.dialect, "sql_pgq");
    }

    #[test]
    fn explicit_cypher_default_in_user_config_keeps_cypher_for_postgres() {
        let project = TempProjectDir::new("explicit-user-cypher");
        let user_config = project.path().join("user.toml");
        std::fs::write(&user_config, "[defaults]\ndialect = \"cypher\"\n")
            .expect("write user config");
        let uri = "postgresql://u:p@localhost:5432/graph";
        let cfg = resolve_with_options(project.path(), Some(&user_config), uri);
        assert!(cfg.defaults_dialect_explicit);
        assert_eq!(cfg.effective.dialect, "cypher");
    }

    #[test]
    fn explicit_cypher_default_in_project_config_keeps_cypher_for_postgres() {
        let project = TempProjectDir::new("explicit-project-cypher");
        std::fs::write(
            project.path().join("voyager.toml"),
            "[defaults]\ndialect = \"cypher\"\n",
        )
        .expect("write project config");
        let uri = "postgresql://u:p@localhost:5432/graph";
        let cfg = resolve_with_options(project.path(), None, uri);
        assert!(cfg.defaults_dialect_explicit);
        assert_eq!(cfg.effective.dialect, "cypher");
    }

    #[test]
    fn explicit_non_cypher_default_still_wins_over_protocol_inference() {
        let project = TempProjectDir::new("explicit-project-age");
        std::fs::write(
            project.path().join("voyager.toml"),
            "[defaults]\ndialect = \"age\"\n",
        )
        .expect("write project config");
        let uri = "postgresql://u:p@localhost:5432/graph";
        let cfg = resolve_with_options(project.path(), None, uri);
        assert!(cfg.defaults_dialect_explicit);
        assert_eq!(cfg.effective.dialect, "age");
    }

    #[test]
    fn config_show_and_resolver_share_dialect_inference() {
        let out = test_out();
        let uri = "postgresql://u:p@localhost:5432/graph?graph=g";
        let cfg = resolve_config_with(
            "config show",
            &args_with(Some(uri)),
            None,
            isolated_options(Some(uri)),
            &out,
        )
        .expect("resolve config");
        assert_eq!(cfg.effective.dialect, "sql_pgq");
        let (parsed, _) = target_uri_for_cfg("config show", &cfg).expect("target");
        assert_eq!(parsed.database.as_deref(), Some("graph"));
        assert_eq!(parsed.params.get("graph").map(String::as_str), Some("g"));
    }

    #[test]
    fn age_scheme_infers_age_and_sets_the_driver_dialect_parameter() {
        let out = test_out();
        let uri = "age://u:p@localhost:5455/voyager_graph";
        let cfg = resolve_config_with(
            "exec",
            &args_with(Some(uri)),
            None,
            isolated_options(Some(uri)),
            &out,
        )
        .expect("resolve config");
        assert_eq!(cfg.effective.dialect, "age");
        let (parsed, _) = target_uri_for_cfg("exec", &cfg).expect("target");
        assert!(parsed.uses_age());
        assert_eq!(
            parsed.params.get("dialect").map(String::as_str),
            Some("age")
        );
    }

    #[test]
    fn explicit_dialect_wins_over_protocol_inference() {
        let out = test_out();
        let uri = "postgresql://u:p@localhost:5432/graph";
        let mut args = args_with(Some(uri));
        args.dialect = Some("iso_gql".to_string());
        let cfg = resolve_config_with("exec", &args, None, isolated_options(Some(uri)), &out)
            .expect("resolve config");
        assert_eq!(cfg.effective.dialect, "iso_gql");
    }

    #[test]
    fn database_graph_and_credentials_are_applied_to_the_target() {
        let out = test_out();
        let uri = "postgresql://user:secret@localhost:5432/original?graph=uri_graph";
        let mut args = args_with(Some(uri));
        args.database = Some("override_db".to_string());
        args.graph_name = Some("override_graph".to_string());
        let target = resolve_connection("exec", &args, None, &out).expect("resolve target");
        assert_eq!(target.uri_source, UriSource::Flag);
        let parsed = &target.parsed;
        assert_eq!(parsed.database.as_deref(), Some("override_db"));
        assert_eq!(
            parsed.params.get("graph").map(String::as_str),
            Some("override_graph")
        );
        assert!(matches!(
            parsed.auth,
            Auth::Basic {
                ref username,
                ref password,
                ..
            } if username == "user" && password == "secret"
        ));
    }

    #[test]
    fn required_target_without_uri_is_an_invalid_input_usage_error() {
        let out = test_out();
        let project = TempProjectDir::new("required-target");
        let cfg = resolve_config_with(
            "exec",
            &args_with(None),
            None,
            options_for(project.path(), None, None),
            &out,
        )
        .expect("resolve config");
        let failure = target_from_cfg("exec", cfg)
            .err()
            .expect("missing URI must fail");
        assert_eq!(failure.error_code, voyager_ogm::ErrorCode::InvalidInput);
        assert_eq!(failure.exit_code(), crate::error::EXIT_USAGE);
    }

    #[test]
    fn optional_target_without_uri_is_none() {
        let out = test_out();
        let project = TempProjectDir::new("optional-target");
        let target = resolve_optional_connection_with(
            "doctor",
            &args_with(None),
            None,
            options_for(project.path(), None, None),
            &out,
        )
        .expect("optional resolve");
        assert!(target.is_none());
    }
}
