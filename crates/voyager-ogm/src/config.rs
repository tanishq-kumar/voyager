//! Project configuration discovery, layered precedence, secret hygiene, and `schema_command` trust.
//!
//! Configuration layers are merged in ascending precedence:
//! 1. Built-in defaults (`limit = 100`, `dialect = "cypher"`, `optimize = true`, ...)
//! 2. User config (`$XDG_CONFIG_HOME/voyager/config.toml` or `~/.config/voyager/config.toml`)
//! 3. Project config (`voyager.toml`, or `pyproject.toml` `[tool.voyager]` as fallback)
//! 4. Local project overrides (`.voyager.local.toml`, expected to be gitignored)
//! 5. Environment variables (`VOYAGER_PROFILE`, `VOYAGER_URI`, `VOYAGER_DIALECT`,
//!    `VOYAGER_OPTIMIZE`, `NO_COLOR`), optionally supplemented by an explicit `--env-file`
//! 6. Explicit CLI flags / caller overrides

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::migrations::checksum::sha256_prefixed;

/// Primary project configuration file name.
pub const VOYAGER_TOML_FILENAME: &str = "voyager.toml";
/// Local gitignored override configuration file name.
pub const VOYAGER_LOCAL_TOML_FILENAME: &str = ".voyager.local.toml";
/// Python project manifest file name checked for `[tool.voyager]`.
pub const PYPROJECT_TOML_FILENAME: &str = "pyproject.toml";
/// Default query limit in `[defaults]`.
pub const DEFAULT_CONFIG_LIMIT: u64 = 100;
/// Default migrations lock TTL in seconds.
pub const DEFAULT_CONFIG_LOCK_TTL_SECONDS: u64 = 300;
/// Minimum sensible migrations lock TTL in seconds (`0` and `1` are rejected).
pub const MIN_CONFIG_LOCK_TTL_SECONDS: u64 = 2;
/// Maximum execution time for `[project] schema_command` in seconds.
pub const SCHEMA_COMMAND_TIMEOUT_SECS: u64 = 60;
/// Maximum bytes captured from `[project] schema_command` stdout or stderr.
const MAX_SCHEMA_COMMAND_OUTPUT_BYTES: usize = 16 * 1024 * 1024;
/// Maximum stderr characters surfaced in a failed `schema_command` error.
const MAX_SCHEMA_COMMAND_STDERR_CHARS: usize = 2048;
/// Default introspection sample size.
pub const DEFAULT_CONFIG_SAMPLE_SIZE: usize = 1000;

/// Raw TOML layer for `[project]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawProjectSection {
    /// Optional project name.
    pub name: Option<String>,
    /// Default connection profile name when `--profile` and `VOYAGER_PROFILE` are unset.
    pub default_profile: Option<String>,
    /// Optional shell command producing Schema Spec v1 JSON on stdout (trust-gated).
    pub schema_command: Option<String>,
}

/// Raw TOML layer for `[migrations]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawMigrationsSection {
    /// Migrations directory path (relative to project root when relative).
    #[serde(alias = "dir")]
    pub directory: Option<PathBuf>,
    /// Checksum manifest path (defaults to `<migrations.directory>/voyager.sum`).
    pub sum_file: Option<PathBuf>,
    /// Default target revision id (or `"head"`) for upgrade/plan commands.
    pub default_target: Option<String>,
    /// Lease lock TTL in seconds.
    pub lock_ttl_seconds: Option<u64>,
}

/// Raw TOML layer for `[defaults]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawDefaultsSection {
    /// Default query dialect (`cypher`, `cypher_25`, `falkordb`, `age`, `iso_gql`, `sql_pgq`, `duck_pgq`).
    pub dialect: Option<String>,
    /// Global default query limit (`100` by default).
    pub limit: Option<u64>,
    /// Whether AST optimization is enabled by default.
    pub optimize: Option<bool>,
    /// AST optimization level (`none`, `standard`, `aggressive`).
    pub optimization_level: Option<String>,
    /// Default identity map toggle for SDK helpers.
    pub enable_identity_map: Option<bool>,
    /// Default entity sample size for introspection/drift.
    pub sample_size: Option<usize>,
}

/// Raw TOML layer for `[ui]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawUiSection {
    /// Enable colored terminal output (overridden to `false` by `NO_COLOR`).
    pub color: Option<bool>,
    /// Preferred output format (`text` or `json`).
    pub format: Option<String>,
}

/// Raw TOML layer for `[shell]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawShellSection {
    /// Refresh schema autocomplete after schema-changing statements.
    pub auto_refresh: Option<bool>,
    /// Show the datatype row in interactive shell tables.
    pub datatypes: Option<bool>,
}

/// Raw TOML layer for `[codegen]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawCodegenSection {
    /// Output directory for generated artifacts.
    pub output_dir: Option<PathBuf>,
    /// Target language (`python`, `rust`, `typescript`).
    pub language: Option<String>,
    /// Target engine/dialect for generated artifacts.
    pub target: Option<String>,
}

/// Raw TOML layer for `[profiles.<name>]`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawProfileSection {
    /// Connection URI.
    pub uri: Option<String>,
    /// Database username.
    pub username: Option<String>,
    /// Environment variable name holding the password.
    pub password_env: Option<String>,
    /// Plaintext password (rejected in `voyager.toml` / `pyproject.toml`, allowed in local/user config).
    pub password: Option<String>,
    /// Profile-specific dialect override.
    pub dialect: Option<String>,
    /// Profile-specific graph name (FalkorDB, PostgreSQL SQL/PGQ, Apache AGE).
    pub graph_name: Option<String>,
    /// Profile-specific target database name.
    pub database: Option<String>,
    /// Refuse all database mutations/migrations when true.
    pub read_only: Option<bool>,
    /// Refuse destructive migrations unless `allow_destructive` is true.
    pub protected: Option<bool>,
    /// Explicitly allow destructive migrations when `protected` is true.
    pub allow_destructive: Option<bool>,
    /// Skip engine-unsupported DDL statements with warnings when true.
    pub allow_unsupported: Option<bool>,
}

impl RawProfileSection {
    fn merge_from(&mut self, higher: Self) {
        if higher.uri.is_some() {
            self.uri = higher.uri;
        }
        if higher.username.is_some() {
            self.username = higher.username;
        }
        if higher.password_env.is_some() {
            self.password_env = higher.password_env;
        }
        if higher.password.is_some() {
            self.password = higher.password;
        }
        if higher.dialect.is_some() {
            self.dialect = higher.dialect;
        }
        if higher.graph_name.is_some() {
            self.graph_name = higher.graph_name;
        }
        if higher.database.is_some() {
            self.database = higher.database;
        }
        if higher.read_only.is_some() {
            self.read_only = higher.read_only;
        }
        if higher.protected.is_some() {
            self.protected = higher.protected;
        }
        if higher.allow_destructive.is_some() {
            self.allow_destructive = higher.allow_destructive;
        }
        if higher.allow_unsupported.is_some() {
            self.allow_unsupported = higher.allow_unsupported;
        }
    }
}

/// Raw TOML configuration file structure.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RawVoyagerConfig {
    /// `[project]` section.
    pub project: Option<RawProjectSection>,
    /// `[migrations]` section.
    pub migrations: Option<RawMigrationsSection>,
    /// `[defaults]` section.
    pub defaults: Option<RawDefaultsSection>,
    /// `[ui]` section.
    pub ui: Option<RawUiSection>,
    /// `[shell]` section.
    pub shell: Option<RawShellSection>,
    /// `[codegen]` section.
    pub codegen: Option<RawCodegenSection>,
    /// Named connection profiles `[profiles.<name>]`.
    #[serde(default)]
    pub profiles: BTreeMap<String, RawProfileSection>,
}

/// Resolved `[project]` settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectSection {
    /// Optional project name.
    pub name: Option<String>,
    /// Configured default profile name.
    pub default_profile: Option<String>,
    /// Configured external schema command (trust-gated).
    pub schema_command: Option<String>,
    /// Whether `schema_command` is currently trusted in the local trust store.
    pub schema_command_trusted: bool,
}

/// Resolved `[migrations]` settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MigrationsSection {
    /// Resolved migrations directory path.
    pub directory: PathBuf,
    /// Optional resolved checksum manifest path (`None` = `<directory>/voyager.sum`).
    pub sum_file: Option<PathBuf>,
    /// Optional default target revision id (or `"head"`).
    pub default_target: Option<String>,
    /// Lease lock TTL in seconds.
    pub lock_ttl_seconds: u64,
}

impl Default for MigrationsSection {
    fn default() -> Self {
        Self {
            directory: PathBuf::from("migrations"),
            sum_file: None,
            default_target: None,
            lock_ttl_seconds: DEFAULT_CONFIG_LOCK_TTL_SECONDS,
        }
    }
}

/// Resolved `[defaults]` settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DefaultsSection {
    /// Default query dialect.
    pub dialect: String,
    /// Global default query limit (`100` by default).
    pub limit: u64,
    /// Whether AST optimization is enabled.
    pub optimize: bool,
    /// AST optimization level (`none`, `standard`, `aggressive`).
    pub optimization_level: String,
    /// Default identity map toggle.
    pub enable_identity_map: bool,
    /// Default introspection/drift sample size.
    pub sample_size: usize,
}

impl Default for DefaultsSection {
    fn default() -> Self {
        Self {
            dialect: "cypher".to_string(),
            limit: DEFAULT_CONFIG_LIMIT,
            optimize: true,
            optimization_level: "standard".to_string(),
            enable_identity_map: true,
            sample_size: DEFAULT_CONFIG_SAMPLE_SIZE,
        }
    }
}

/// Resolved `[ui]` settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UiSection {
    /// Whether terminal color output is enabled.
    pub color: bool,
    /// Default CLI output format (`text` or `json`).
    pub format: String,
}

impl Default for UiSection {
    fn default() -> Self {
        Self {
            color: true,
            format: "text".to_string(),
        }
    }
}

/// Resolved `[shell]` settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellSection {
    /// Refresh schema autocomplete after schema-changing statements.
    pub auto_refresh: bool,
    /// Show the datatype row in interactive shell tables.
    pub datatypes: bool,
}

impl Default for ShellSection {
    fn default() -> Self {
        Self {
            auto_refresh: false,
            datatypes: true,
        }
    }
}

/// Resolved `[codegen]` settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodegenSection {
    /// Resolved codegen output directory.
    pub output_dir: Option<PathBuf>,
    /// Target language.
    pub language: Option<String>,
    /// Target engine/dialect.
    pub target: Option<String>,
}

/// Resolved connection profile (`[profiles.<name>]`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfileConfig {
    /// Connection URI.
    pub uri: Option<String>,
    /// Username.
    pub username: Option<String>,
    /// Environment variable holding the password.
    pub password_env: Option<String>,
    /// Optional plaintext password (only from local/user config; redacted before display).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// Profile dialect.
    pub dialect: Option<String>,
    /// Profile graph name.
    pub graph_name: Option<String>,
    /// Profile target database name.
    pub database: Option<String>,
    /// Refuse all database mutations/migrations.
    pub read_only: bool,
    /// Refuse destructive migrations unless `allow_destructive` is true.
    pub protected: bool,
    /// Explicitly allow destructive migrations under `protected`.
    pub allow_destructive: bool,
    /// Skip unsupported DDL constructs with warnings.
    pub allow_unsupported: bool,
}

impl ProfileConfig {
    fn from_raw(raw: RawProfileSection) -> Self {
        Self {
            uri: raw.uri,
            username: raw.username,
            password_env: raw.password_env,
            password: raw.password,
            dialect: raw.dialect,
            graph_name: raw.graph_name,
            database: raw.database,
            read_only: raw.read_only.unwrap_or(false),
            protected: raw.protected.unwrap_or(false),
            allow_destructive: raw.allow_destructive.unwrap_or(false),
            allow_unsupported: raw.allow_unsupported.unwrap_or(false),
        }
    }

    fn redacted(&self, redact_uri: &impl Fn(&str) -> String) -> Self {
        Self {
            uri: self.uri.as_deref().map(redact_uri),
            username: self.username.clone(),
            password_env: self.password_env.clone(),
            password: self.password.as_ref().map(|p| {
                if p.is_empty() {
                    String::new()
                } else {
                    "***".to_string()
                }
            }),
            dialect: self.dialect.clone(),
            graph_name: self.graph_name.clone(),
            database: self.database.clone(),
            read_only: self.read_only,
            protected: self.protected,
            allow_destructive: self.allow_destructive,
            allow_unsupported: self.allow_unsupported,
        }
    }
}

/// Discovered configuration file paths.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConfigSources {
    /// User configuration file (`~/.config/voyager/config.toml`), if present.
    pub user_config: Option<PathBuf>,
    /// Project configuration file (`voyager.toml` or `pyproject.toml`), if present.
    pub project_config: Option<PathBuf>,
    /// Local override configuration file (`.voyager.local.toml`), if present.
    pub local_config: Option<PathBuf>,
    /// Explicit `--env-file` path, if supplied.
    pub env_file: Option<PathBuf>,
}

/// Effective resolved connection and execution settings across all precedence layers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EffectiveSettings {
    /// Selected active profile name, if any.
    pub profile: Option<String>,
    /// Effective connection URI (`CLI --uri > explicit profile > VOYAGER_URI > active profile.uri`).
    pub uri: Option<String>,
    /// Whether [`Self::uri`] came from the active profile rather than `--uri` or `VOYAGER_URI`.
    #[serde(skip)]
    pub uri_from_profile: bool,
    /// Effective username.
    pub username: Option<String>,
    /// Effective password environment variable name.
    pub password_env: Option<String>,
    /// Effective plaintext password from local/user config (never populated from `voyager.toml`; redacted in display).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// Effective query dialect (`CLI > VOYAGER_DIALECT > active profile.dialect > defaults.dialect`).
    pub dialect: String,
    /// Effective graph name.
    pub graph_name: Option<String>,
    /// Effective database name.
    pub database: Option<String>,
    /// Effective read-only guardrail.
    pub read_only: bool,
    /// Effective protected guardrail.
    pub protected: bool,
    /// Effective allow-destructive guardrail.
    pub allow_destructive: bool,
    /// Effective allow-unsupported flag.
    pub allow_unsupported: bool,
    /// Effective default query limit.
    pub limit: u64,
    /// Effective AST optimization toggle.
    pub optimize: bool,
    /// Effective AST optimization level.
    pub optimization_level: String,
    /// Effective terminal color toggle.
    pub color: bool,
    /// Effective CLI output format.
    pub format: String,
}

/// Fully resolved project configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedVoyagerConfig {
    /// Root directory of the discovered project config (or local config), if any.
    pub project_root: Option<PathBuf>,
    /// Source file paths contributing to this configuration.
    pub sources: ConfigSources,
    /// Active profile name, if resolved.
    pub active_profile: Option<String>,
    /// Effective merged settings for the active command/session.
    pub effective: EffectiveSettings,
    /// Resolved `[project]` section.
    pub project: ProjectSection,
    /// Resolved `[migrations]` section.
    pub migrations: MigrationsSection,
    /// Resolved `[defaults]` section.
    pub defaults: DefaultsSection,
    /// True when `[defaults] dialect` was set explicitly by a config file or environment layer.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub defaults_dialect_explicit: bool,
    /// Resolved `[ui]` section.
    pub ui: UiSection,
    /// Resolved `[shell]` section.
    pub shell: ShellSection,
    /// Resolved `[codegen]` section.
    pub codegen: CodegenSection,
    /// All resolved named profiles.
    pub profiles: BTreeMap<String, ProfileConfig>,
    /// Non-fatal hygiene or configuration warnings.
    pub warnings: Vec<String>,
    /// True when `allow_destructive` was enabled solely by the committed project config file.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub project_allow_destructive_only: bool,
    /// True when `allow_unsupported` was enabled solely by the committed project config file.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub project_allow_unsupported_only: bool,
    /// Committed-profile `password_env` names that `voyager trust` records for this project.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub committed_password_env: Vec<String>,
    /// Committed-profile `password_env` bindings (profile + URI target) for `voyager trust`.
    #[serde(skip)]
    pub committed_env_bindings: Vec<TrustedEnvBinding>,
    /// Variables parsed from explicit `--env-file` (excluded from serialization).
    #[serde(skip)]
    env_file_vars: BTreeMap<String, String>,
    /// Extra injected env overrides for testing (excluded from serialization).
    #[serde(skip)]
    env_overrides: BTreeMap<String, String>,
    /// When true, process environment variables are ignored during lookups (test isolation).
    #[serde(skip)]
    ignore_process_env: bool,
}

impl ResolvedVoyagerConfig {
    /// Returns a copy with every URI, password, and `schema_command` secret redacted.
    pub fn redacted(&self, redact_uri: impl Fn(&str) -> String) -> Self {
        let mut out = self.clone();
        out.project.schema_command = out.project.schema_command.as_deref().map(redact_command);
        out.effective.uri = out.effective.uri.as_deref().map(&redact_uri);
        out.effective.password = out.effective.password.as_ref().map(|p| {
            if p.is_empty() {
                String::new()
            } else {
                "***".to_string()
            }
        });
        for profile in out.profiles.values_mut() {
            *profile = profile.redacted(&redact_uri);
        }
        out
    }

    /// Looks up an environment variable across test overrides, process env, and `--env-file` (if loaded).
    pub fn lookup_env(&self, key: &str) -> Option<String> {
        if let Some(val) = self.env_overrides.get(key) {
            return Some(val.clone());
        }
        if !self.ignore_process_env
            && let Ok(val) = env::var(key)
        {
            return Some(val);
        }
        self.env_file_vars.get(key).cloned()
    }

    /// Resolves the password for the effective connection, reading `password_env` if configured.
    ///
    /// Returns `Error::ConfigError` with missing-credentials context when `password_env` is named
    /// on the active profile or override but is unset.
    pub fn resolve_effective_password(
        &self,
        override_password_env: Option<&str>,
    ) -> Result<Option<String>> {
        if let Some(var_name) = override_password_env.or(self.effective.password_env.as_deref()) {
            let value = self.lookup_env(var_name).ok_or_else(|| {
                Error::ConfigError(format!(
                    "Environment variable '{var_name}' is not set (configured via password_env)"
                ))
            })?;
            return Ok(Some(value));
        }
        Ok(self.effective.password.clone())
    }
}

/// Options controlling configuration discovery, env-file loading, and CLI overrides.
#[derive(Debug, Clone, Default)]
pub struct ConfigLoadOptions {
    /// Starting directory (or file inside it) for upward project discovery; defaults to `cwd`.
    pub start_dir: Option<PathBuf>,
    /// Optional explicit user config path (defaults to `~/.config/voyager/config.toml`).
    pub user_config_path: Option<PathBuf>,
    /// Optional explicit trust store path (defaults to `~/.config/voyager/trusted.toml`).
    pub trust_file_path: Option<PathBuf>,
    /// Opt-in `--env-file` path. Never auto-loaded unless provided here.
    pub env_file: Option<PathBuf>,
    /// Extra environment variable map (checked before `std::env::var`, useful for tests).
    pub env_overrides: BTreeMap<String, String>,
    /// Ignore ambient `std::env::var` lookups (useful for deterministic isolated tests).
    pub ignore_process_env: bool,
    /// Internal: let `voyager trust` inspect committed `password_env` names before they are trusted.
    pub allow_untrusted_committed_env: bool,
    /// Internal: let `voyager config show` and `voyager trust` inspect out-of-root committed paths.
    pub allow_outside_committed_paths: bool,
    /// Explicit `--dir` override for `[migrations] directory` (applied before containment checks).
    pub migrations_dir: Option<PathBuf>,
    /// Explicit override for `[migrations] sum_file` (applied before containment checks).
    pub sum_file: Option<PathBuf>,
    /// CLI `--profile` override.
    pub profile: Option<String>,
    /// CLI `--uri` override.
    pub uri: Option<String>,
    /// CLI `--dialect` override.
    pub dialect: Option<String>,
    /// CLI `--optimize` / `--no-optimize` override.
    pub optimize: Option<bool>,
    /// CLI `--optimization-level` override.
    pub optimization_level: Option<String>,
    /// CLI `--username` override.
    pub username: Option<String>,
    /// CLI `--password-env` override.
    pub password_env: Option<String>,
    /// CLI `--graph-name` override.
    pub graph_name: Option<String>,
    /// CLI `--database` override.
    pub database: Option<String>,
    /// CLI `--read-only` / `--no-read-only` override.
    pub read_only: Option<bool>,
    /// CLI `--protected` / `--no-protected` override.
    pub protected: Option<bool>,
    /// CLI `--allow-destructive` / `--no-allow-destructive` override.
    pub allow_destructive: Option<bool>,
    /// CLI `--allow-unsupported` / `--no-allow-unsupported` override.
    pub allow_unsupported: Option<bool>,
}

/// Entry stored in `~/.config/voyager/trusted.toml` for `[project] schema_command`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedCommandEntry {
    /// Canonical project root directory path.
    pub project_root: String,
    /// Redacted `schema_command` string for display; trust verification matches `sha256`.
    pub command: String,
    /// `sha256:<hex>` digest of the raw `schema_command` and its project-local inputs.
    pub sha256: String,
    /// Project-relative files hashed into `sha256`, so a change to any of them invalidates trust.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inputs: Vec<TrustedInput>,
    /// Environment variable names this entry allows a committed profile to read.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_env: Vec<String>,
    /// Per-profile committed `password_env` permissions bound to each profile's URI target.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env_bindings: Vec<TrustedEnvBinding>,
    /// Unix epoch milliseconds when trusted.
    pub trusted_at_ms: i64,
}

/// One committed `password_env` approval bound to a profile and its URI scheme/host/port.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedEnvBinding {
    /// Profile name (`[profiles.<name>]`).
    pub profile: String,
    /// Environment variable name allowed for this profile.
    pub password_env: String,
    /// Normalized `scheme://host[:port]` target of the profile's committed URI (if any).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uri_target: Option<String>,
}

/// One project-relative file whose content is bound to a trust record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustedInput {
    /// Path relative to the project root, using `/` separators.
    pub path: String,
    /// `sha256:<hex>` digest of the file content.
    pub sha256: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct TrustedStore {
    #[serde(default)]
    trusted: Vec<TrustedCommandEntry>,
}

/// Resolves the default user configuration directory (`$XDG_CONFIG_HOME/voyager` or `$HOME/.config/voyager`).
pub fn default_voyager_config_dir() -> Option<PathBuf> {
    if let Ok(xdg) = env::var("XDG_CONFIG_HOME") {
        let trimmed = xdg.trim();
        if !trimmed.is_empty() {
            return Some(PathBuf::from(trimmed).join("voyager"));
        }
    }
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(|home| PathBuf::from(home).join(".config").join("voyager"))
}

/// Resolves the default user config file path (`~/.config/voyager/config.toml`).
pub fn default_user_config_path() -> Option<PathBuf> {
    default_voyager_config_dir().map(|d| d.join("config.toml"))
}

/// Resolves the default trust store path (`~/.config/voyager/trusted.toml`).
pub fn default_trust_file_path() -> Option<PathBuf> {
    default_voyager_config_dir().map(|d| d.join("trusted.toml"))
}

/// Parses an explicit `--env-file` (`KEY=VALUE`, optional `export `, `#` comments, single/double quotes).
pub fn parse_env_file(path: &Path) -> Result<BTreeMap<String, String>> {
    let content = fs::read_to_string(path).map_err(|err| {
        Error::ConfigError(format!("Cannot read env file '{}': {err}", path.display()))
    })?;
    let mut vars = BTreeMap::new();
    for (idx, raw_line) in content.lines().enumerate() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let line = trimmed
            .strip_prefix("export ")
            .map(str::trim_start)
            .unwrap_or(trimmed);
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            return Err(Error::ConfigError(format!(
                "Malformed line {} in env file '{}': expected KEY=VALUE",
                idx + 1,
                path.display()
            )));
        };
        let key = raw_key.trim();
        if key.is_empty() {
            return Err(Error::ConfigError(format!(
                "Empty variable name on line {} in env file '{}'",
                idx + 1,
                path.display()
            )));
        }
        let val = unquote_env_value(strip_env_comment(raw_val));
        vars.insert(key.to_string(), val);
    }
    Ok(vars)
}

/// Strips an unquoted trailing ` # comment`, keeping `#` inside quoted values and after a
/// closing quote when it belongs to the value (only whitespace before a comment marker starts
/// one).
fn strip_env_comment(raw: &str) -> &str {
    let raw = raw.trim();
    if let Some(quote) = raw.chars().next().filter(|ch| *ch == '"' || *ch == '\'') {
        let mut escaped = false;
        for (index, ch) in raw.char_indices().skip(1) {
            if quote == '"' && escaped {
                escaped = false;
                continue;
            }
            if quote == '"' && ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == quote {
                let rest = &raw[index + ch.len_utf8()..];
                if rest.trim().is_empty() || rest.trim_start().starts_with('#') {
                    return &raw[..index + ch.len_utf8()];
                }
                return raw;
            }
        }
        return raw;
    }
    let mut previous_whitespace = false;
    for (index, ch) in raw.char_indices() {
        if ch == '#' && previous_whitespace {
            return raw[..index].trim_end();
        }
        previous_whitespace = ch.is_whitespace();
    }
    raw
}

fn unquote_env_value(raw: &str) -> String {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        return out;
    }
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        return raw[1..raw.len() - 1].to_string();
    }
    raw.to_string()
}

fn format_toml_error(err: &toml::de::Error, source: Option<&str>) -> String {
    let msg = err.message();
    if let (Some(span), Some(src)) = (err.span(), source) {
        let offset = span.start.min(src.len());
        let prefix = &src[..offset];
        let line = prefix.bytes().filter(|&b| b == b'\n').count() + 1;
        let col = prefix
            .rsplit_once('\n')
            .map(|(_, tail)| tail.chars().count() + 1)
            .unwrap_or_else(|| prefix.chars().count() + 1);
        format!("TOML parse error at line {line}, column {col}: {msg}")
    } else {
        format!("TOML parse error: {msg}")
    }
}

fn parse_voyager_toml_str(content: &str, path: &Path) -> Result<RawVoyagerConfig> {
    toml::from_str::<RawVoyagerConfig>(content).map_err(|err| {
        Error::ConfigError(format!(
            "Invalid TOML in '{}': {}",
            path.display(),
            format_toml_error(&err, Some(content))
        ))
    })
}

fn parse_pyproject_voyager(path: &Path) -> Result<Option<RawVoyagerConfig>> {
    let content = fs::read_to_string(path)
        .map_err(|err| Error::ConfigError(format!("Cannot read '{}': {err}", path.display())))?;
    let doc: toml::Value = toml::from_str(&content).map_err(|err| {
        Error::ConfigError(format!(
            "Invalid TOML in '{}': {}",
            path.display(),
            format_toml_error(&err, Some(&content))
        ))
    })?;
    let Some(voyager_val) = doc.get("tool").and_then(|tool| tool.get("voyager")) else {
        return Ok(None);
    };
    let parsed = voyager_val
        .clone()
        .try_into::<RawVoyagerConfig>()
        .map_err(|err| {
            Error::ConfigError(format!(
                "Invalid [tool.voyager] configuration in '{}': {}",
                path.display(),
                format_toml_error(&err, None)
            ))
        })?;
    Ok(Some(parsed))
}

const VOYAGER_URI_PREFIXES: &[&str] = &[
    "voyager+native:",
    "voyager+bridge:",
    "voyager-drivers:",
    "voyager:",
    "vn:",
    "voy:",
];

/// Returns the `(start, end)` byte range of the userinfo password in `raw`, if present.
///
/// Well-formed URIs are parsed with `url::Url` so `@` inside paths, queries, or fragments is
/// never mistaken for userinfo. Only unparseable URIs (such as unencoded `/`, `?`, or `#`
/// inside an embedded password) fall back to scanning up to the last `@` after `://`.
pub fn uri_userinfo_password_span(raw: &str) -> Option<(usize, usize)> {
    let mut prefix_len = 0usize;
    let mut rest_with_scheme = raw;
    for prefix in VOYAGER_URI_PREFIXES {
        if let Some(after) = raw.strip_prefix(prefix) {
            prefix_len = prefix.len();
            rest_with_scheme = after;
            break;
        }
    }

    let scheme_end = rest_with_scheme.find("://")?;
    let authority_start = prefix_len + scheme_end + 3;
    let after_scheme = &raw[authority_start..];

    if !uri_userinfo_looks_malformed(after_scheme)
        && let Ok(parsed) = url::Url::parse(rest_with_scheme)
        && !parsed.cannot_be_a_base()
    {
        parsed.password()?;
        let authority_end = after_scheme
            .find(['/', '?', '#'])
            .unwrap_or(after_scheme.len());
        let authority = &after_scheme[..authority_end];
        let at = authority.rfind('@')?;
        let userinfo = &authority[..at];
        let colon = userinfo.find(':')?;
        return Some((authority_start + colon + 1, authority_start + at));
    }

    let at = after_scheme.rfind('@')?;
    let userinfo = &after_scheme[..at];
    let colon = userinfo.find(':')?;
    Some((authority_start + colon + 1, authority_start + at))
}

/// Detects userinfo that `url::Url` may accept but that was almost certainly meant as a
/// password containing an unencoded space, `#`, `/`, or `?`. Parsing such a URI can move
/// part of the password into the host or fragment, so redaction must mask up to the last
/// `@` instead of trusting the parsed authority.
fn uri_userinfo_looks_malformed(after_scheme: &str) -> bool {
    let Some(first_at) = after_scheme.find('@') else {
        return false;
    };
    let prefix = &after_scheme[..first_at];
    if prefix.chars().any(char::is_whitespace) {
        return true;
    }
    let Some(first_delimiter) = after_scheme.find(['/', '?', '#']) else {
        return false;
    };
    if first_delimiter >= first_at {
        return false;
    }
    let before_delimiter = &after_scheme[..first_delimiter];
    let Some(colon) = before_delimiter.find(':') else {
        return false;
    };
    let after_colon = &before_delimiter[colon + 1..];
    !after_colon.is_empty() && !after_colon.chars().all(|c| c.is_ascii_digit())
}

fn uri_has_embedded_credential(uri: &str) -> bool {
    if let Some((start, end)) = uri_userinfo_password_span(uri)
        && end > start
    {
        return true;
    }
    if let Some(q_pos) = uri.find(['?', '#']) {
        let body = &uri[q_pos + 1..];
        for segment in body.split('#') {
            let pairs = segment.split_once('?').map_or(segment, |(_, q)| q);
            for part in pairs.split('&') {
                if let Some((k, v)) = part.split_once('=')
                    && matches!(
                        k.to_ascii_lowercase().as_str(),
                        "password" | "token" | "secret"
                    )
                    && !v.is_empty()
                {
                    return true;
                }
            }
        }
    }
    false
}

fn is_sensitive_token_name(key: &str) -> bool {
    let k = key.trim_start_matches('-').to_ascii_lowercase();
    k.contains("password")
        || k.contains("passwd")
        || k.contains("secret")
        || k.contains("token")
        || k.contains("api_key")
        || k.contains("apikey")
        || k.contains("api-key")
        || k.contains("credential")
        || k == "auth"
        || k.ends_with("_auth")
}

fn redact_uri_inline(raw: &str) -> String {
    let mut out = if let Some((start, end)) = uri_userinfo_password_span(raw) {
        format!("{}***{}", &raw[..start], &raw[end..])
    } else {
        raw.to_string()
    };
    if let Some(q_pos) = out.find(['?', '#']) {
        let (prefix, tail) = out.split_at(q_pos);
        let sep = &tail[..1];
        let body = &tail[1..];
        let mut rebuilt = String::with_capacity(out.len());
        rebuilt.push_str(prefix);
        rebuilt.push_str(sep);
        for (idx, part) in body.split('&').enumerate() {
            if idx > 0 {
                rebuilt.push('&');
            }
            if let Some((k, v)) = part.split_once('=')
                && is_sensitive_token_name(k)
                && !v.is_empty()
            {
                rebuilt.push_str(k);
                rebuilt.push_str("=***");
            } else {
                rebuilt.push_str(part);
            }
        }
        out = rebuilt;
    }
    out
}

/// Redacts inline credentials, sensitive flags/env-assignments, and URIs from a shell command or stderr snippet.
pub fn redact_command(cmd: &str) -> String {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut chars = cmd.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            current.push(ch);
            if ch == '\\'
                && q == '"'
                && let Some(next_ch) = chars.next()
            {
                current.push(next_ch);
                continue;
            }
            if ch == q {
                quote = None;
            }
            continue;
        }
        if ch.is_whitespace() {
            if !current.is_empty() {
                tokens.push(std::mem::take(&mut current));
            }
        } else {
            if ch == '\'' || ch == '"' {
                quote = Some(ch);
            }
            current.push(ch);
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }

    let mut out = Vec::with_capacity(tokens.len());
    let mut mask_next = false;
    for tok in tokens {
        if mask_next {
            mask_next = false;
            out.push("***".to_string());
            continue;
        }
        if tok.eq_ignore_ascii_case("bearer") {
            mask_next = true;
            out.push(tok);
            continue;
        }
        if let Some((k, v)) = tok.split_once('=')
            && is_sensitive_token_name(k)
            && !v.is_empty()
        {
            out.push(format!("{k}=***"));
            continue;
        }
        if tok.starts_with('-') && is_sensitive_token_name(&tok) {
            mask_next = true;
            out.push(tok);
            continue;
        }
        if tok.contains("://") {
            let trimmed = tok.trim_matches(|c| c == '\'' || c == '"');
            let redacted = redact_uri_inline(trimmed);
            if tok.len() >= 2 && tok.starts_with('\'') && tok.ends_with('\'') {
                out.push(format!("'{redacted}'"));
            } else if tok.len() >= 2 && tok.starts_with('"') && tok.ends_with('"') {
                out.push(format!("\"{redacted}\""));
            } else {
                out.push(redacted);
            }
            continue;
        }
        out.push(tok);
    }
    out.join(" ")
}

fn check_committed_secret_hygiene(raw: &RawVoyagerConfig, path: &Path) -> Result<()> {
    for (name, profile) in &raw.profiles {
        if profile.password.is_some() {
            return Err(Error::ConfigError(format!(
                "Plaintext 'password' is not allowed in '{}' for profile '{name}'; use 'password_env' or '.voyager.local.toml'",
                path.display()
            )));
        }
        if let Some(uri) = profile.uri.as_deref()
            && uri_has_embedded_credential(uri)
        {
            return Err(Error::ConfigError(format!(
                "Embedded credential in URI is not allowed in '{}' for profile '{name}'; use 'password_env' or '.voyager.local.toml'",
                path.display()
            )));
        }
    }
    Ok(())
}

/// Upper bound for the local tracking probe; git must never hang config loading.
const GIT_TRACKING_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Runs a git command with repository-controlled configuration hooks disabled.
fn git_command() -> Command {
    let mut command = Command::new("git");
    command
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "core.untrackedCache=false",
        ])
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn run_git_with_timeout(command: &mut Command, timeout: Duration) -> Option<std::process::Output> {
    let mut child = command.spawn().ok()?;
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return child.wait_with_output().ok(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Err(_) => return None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalConfigStatus {
    /// Git confirmed the file is in the repository and not tracked (untracked or ignored).
    UntrackedOrIgnored,
    /// Git confirmed the file is tracked in the index.
    Tracked,
    /// Tracking status could not be determined (no git repo, git unavailable, error, or timeout).
    Indeterminate,
}

fn probe_local_config_status(local_path: &Path) -> LocalConfigStatus {
    let Some(parent) = local_path.parent() else {
        return LocalConfigStatus::Indeterminate;
    };
    let Some(file_name) = local_path.file_name() else {
        return LocalConfigStatus::Indeterminate;
    };
    let mut command = git_command();
    command
        .arg("ls-files")
        .arg("--error-unmatch")
        .arg(file_name)
        .current_dir(parent);
    match run_git_with_timeout(&mut command, GIT_TRACKING_PROBE_TIMEOUT) {
        Some(output) if output.status.success() => LocalConfigStatus::Tracked,
        Some(output) if output.status.code() == Some(1) => LocalConfigStatus::UntrackedOrIgnored,
        _ => LocalConfigStatus::Indeterminate,
    }
}

fn warn_if_local_config_tracked(local_path: &Path, warnings: &mut Vec<String>) -> bool {
    match probe_local_config_status(local_path) {
        LocalConfigStatus::Tracked => {
            warnings.push(format!(
                "Local override file '{}' is tracked by git; untrack it (`git rm --cached {}`) and add it to .gitignore",
                local_path.display(),
                VOYAGER_LOCAL_TOML_FILENAME
            ));
            true
        }
        LocalConfigStatus::Indeterminate => true,
        LocalConfigStatus::UntrackedOrIgnored => false,
    }
}

fn merge_raw_config(base: &mut RawVoyagerConfig, higher: RawVoyagerConfig) {
    if let Some(p) = higher.project {
        let dst = base.project.get_or_insert_with(RawProjectSection::default);
        if p.name.is_some() {
            dst.name = p.name;
        }
        if p.default_profile.is_some() {
            dst.default_profile = p.default_profile;
        }
        if p.schema_command.is_some() {
            dst.schema_command = p.schema_command;
        }
    }
    if let Some(m) = higher.migrations {
        let dst = base
            .migrations
            .get_or_insert_with(RawMigrationsSection::default);
        if m.directory.is_some() {
            dst.directory = m.directory;
        }
        if m.sum_file.is_some() {
            dst.sum_file = m.sum_file;
        }
        if m.default_target.is_some() {
            dst.default_target = m.default_target;
        }
        if m.lock_ttl_seconds.is_some() {
            dst.lock_ttl_seconds = m.lock_ttl_seconds;
        }
    }
    if let Some(d) = higher.defaults {
        let dst = base
            .defaults
            .get_or_insert_with(RawDefaultsSection::default);
        if d.dialect.is_some() {
            dst.dialect = d.dialect;
        }
        if d.limit.is_some() {
            dst.limit = d.limit;
        }
        if d.optimize.is_some() {
            dst.optimize = d.optimize;
        }
        if d.optimization_level.is_some() {
            dst.optimization_level = d.optimization_level;
        }
        if d.enable_identity_map.is_some() {
            dst.enable_identity_map = d.enable_identity_map;
        }
        if d.sample_size.is_some() {
            dst.sample_size = d.sample_size;
        }
    }
    if let Some(u) = higher.ui {
        let dst = base.ui.get_or_insert_with(RawUiSection::default);
        if u.color.is_some() {
            dst.color = u.color;
        }
        if u.format.is_some() {
            dst.format = u.format;
        }
    }
    if let Some(s) = higher.shell {
        let dst = base.shell.get_or_insert_with(RawShellSection::default);
        if s.auto_refresh.is_some() {
            dst.auto_refresh = s.auto_refresh;
        }
        if s.datatypes.is_some() {
            dst.datatypes = s.datatypes;
        }
    }
    if let Some(c) = higher.codegen {
        let dst = base.codegen.get_or_insert_with(RawCodegenSection::default);
        if c.output_dir.is_some() {
            dst.output_dir = c.output_dir;
        }
        if c.language.is_some() {
            dst.language = c.language;
        }
        if c.target.is_some() {
            dst.target = c.target;
        }
    }
    for (name, profile) in higher.profiles {
        base.profiles
            .entry(name)
            .and_modify(|existing| existing.merge_from(profile.clone()))
            .or_insert(profile);
    }
}

struct DiscoveredProject {
    project_root: Option<PathBuf>,
    project_config_path: Option<PathBuf>,
    project_raw: Option<RawVoyagerConfig>,
    local_config_path: Option<PathBuf>,
    local_raw: Option<RawVoyagerConfig>,
    local_is_committed: bool,
}

#[cfg(unix)]
fn current_unix_uid() -> Option<u32> {
    if let Ok(status) = fs::read_to_string("/proc/self/status") {
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                return rest
                    .split_whitespace()
                    .nth(1)
                    .and_then(|value| value.parse().ok());
            }
        }
    }
    let output = Command::new("id").arg("-u").output().ok()?;
    String::from_utf8(output.stdout).ok()?.trim().parse().ok()
}

#[cfg(unix)]
fn config_file_owner_allowed(path: &Path, warnings: &mut Vec<String>) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return true;
    };
    let owner = metadata.uid();
    let Some(current) = current_unix_uid() else {
        return true;
    };
    if owner == current || owner == 0 {
        return true;
    }
    warnings.push(format!(
        "CONFIG_FILE_OWNER_UNTRUSTED: skipping '{}': owner uid {owner} is neither the current user ({current}) nor root; fix file ownership or run from an owned project directory",
        path.display()
    ));
    false
}

#[cfg(not(unix))]
fn config_file_owner_allowed(_path: &Path, _warnings: &mut Vec<String>) -> bool {
    true
}

#[cfg(unix)]
fn same_filesystem(left: &Path, right: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(left), fs::metadata(right)) {
        (Ok(left), Ok(right)) => left.dev() == right.dev(),
        _ => true,
    }
}

#[cfg(not(unix))]
fn same_filesystem(_left: &Path, _right: &Path) -> bool {
    true
}

fn same_path(left: &Path, right: &Path) -> bool {
    match (fs::canonicalize(left), fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

fn check_project_config_candidate(path: &Path, warnings: &mut Vec<String>) -> Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => {
            return Err(Error::ConfigError(format!(
                "Cannot inspect '{}': {err}",
                path.display()
            )));
        }
    };
    if meta.file_type().is_symlink() {
        return Err(Error::ConfigError(format!(
            "Refusing symlinked configuration file '{}'",
            path.display()
        )));
    }
    if !meta.is_file() {
        return Ok(false);
    }
    Ok(config_file_owner_allowed(path, warnings))
}

fn find_config_above(stopped_dir: &Path) -> Option<PathBuf> {
    let mut cursor = stopped_dir.parent()?;
    for _ in 0..64 {
        for name in [VOYAGER_TOML_FILENAME, VOYAGER_LOCAL_TOML_FILENAME] {
            let candidate = cursor.join(name);
            if fs::symlink_metadata(&candidate)
                .is_ok_and(|m| m.is_file() || m.file_type().is_symlink())
            {
                return Some(candidate);
            }
        }
        let pyproject = cursor.join(PYPROJECT_TOML_FILENAME);
        if fs::symlink_metadata(&pyproject).is_ok_and(|m| m.is_file() || m.file_type().is_symlink())
            && fs::metadata(&pyproject).is_ok_and(|m| m.is_file())
            && parse_pyproject_voyager(&pyproject).ok().flatten().is_some()
        {
            return Some(pyproject);
        }
        let Some(parent) = cursor.parent() else {
            break;
        };
        if parent == cursor {
            break;
        }
        cursor = parent;
    }
    None
}

fn check_pyproject_candidate(
    path: &Path,
    warnings: &mut Vec<String>,
) -> Result<Option<RawVoyagerConfig>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => {
            return Err(Error::ConfigError(format!(
                "Cannot inspect '{}': {err}",
                path.display()
            )));
        }
    };
    if meta.file_type().is_symlink() {
        if !fs::metadata(path).is_ok_and(|m| m.is_file()) {
            return Ok(None);
        }
        let Ok(content) = fs::read_to_string(path) else {
            return Ok(None);
        };
        let Ok(doc) = toml::from_str::<toml::Value>(&content) else {
            return Ok(None);
        };
        if doc
            .get("tool")
            .and_then(|tool| tool.get("voyager"))
            .is_some()
        {
            return Err(Error::ConfigError(format!(
                "Refusing symlinked configuration file '{}'",
                path.display()
            )));
        }
        return Ok(None);
    }
    if !meta.is_file() {
        return Ok(None);
    }
    let Some(parsed) = parse_pyproject_voyager(path)? else {
        return Ok(None);
    };
    if !config_file_owner_allowed(path, warnings) {
        return Ok(None);
    }
    Ok(Some(parsed))
}

fn discover_project_layers(
    start_dir: &Path,
    warnings: &mut Vec<String>,
) -> Result<DiscoveredProject> {
    let home = env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    discover_project_layers_with_home(start_dir, warnings, home.as_deref())
}

fn discover_project_layers_with_home(
    start_dir: &Path,
    warnings: &mut Vec<String>,
    home: Option<&Path>,
) -> Result<DiscoveredProject> {
    let mut current = if start_dir.is_file() {
        start_dir.parent().unwrap_or(start_dir).to_path_buf()
    } else {
        start_dir.to_path_buf()
    };

    let mut project_root: Option<PathBuf> = None;
    let mut project_config_path: Option<PathBuf> = None;
    let mut project_raw: Option<RawVoyagerConfig> = None;
    let mut local_config_path: Option<PathBuf> = None;
    let mut local_raw: Option<RawVoyagerConfig> = None;
    let mut local_is_committed = false;

    loop {
        if local_config_path.is_none() {
            let candidate_local = current.join(VOYAGER_LOCAL_TOML_FILENAME);
            if check_project_config_candidate(&candidate_local, warnings)? {
                local_is_committed = warn_if_local_config_tracked(&candidate_local, warnings);
                let text = fs::read_to_string(&candidate_local).map_err(|err| {
                    Error::ConfigError(format!(
                        "Cannot read '{}': {err}",
                        candidate_local.display()
                    ))
                })?;
                let parsed = parse_voyager_toml_str(&text, &candidate_local)?;
                if local_is_committed {
                    check_committed_secret_hygiene(&parsed, &candidate_local)?;
                }
                local_raw = Some(parsed);
                local_config_path = Some(candidate_local);
                if project_root.is_none() {
                    project_root = Some(current.clone());
                }
            }
        }

        if project_config_path.is_none() {
            let candidate_voyager = current.join(VOYAGER_TOML_FILENAME);
            let candidate_pyproject = current.join(PYPROJECT_TOML_FILENAME);
            let has_voyager = check_project_config_candidate(&candidate_voyager, warnings)?;
            let pyproject_parsed = check_pyproject_candidate(&candidate_pyproject, warnings)?;

            match (has_voyager, pyproject_parsed) {
                (true, Some(_)) => {
                    return Err(Error::ConfigError(format!(
                        "Conflicting project configuration in '{}': both {} and {} [tool.voyager] exist; remove one",
                        current.display(),
                        VOYAGER_TOML_FILENAME,
                        PYPROJECT_TOML_FILENAME
                    )));
                }
                (true, None) => {
                    let text = fs::read_to_string(&candidate_voyager).map_err(|err| {
                        Error::ConfigError(format!(
                            "Cannot read '{}': {err}",
                            candidate_voyager.display()
                        ))
                    })?;
                    let parsed = parse_voyager_toml_str(&text, &candidate_voyager)?;
                    check_committed_secret_hygiene(&parsed, &candidate_voyager)?;
                    project_raw = Some(parsed);
                    project_config_path = Some(candidate_voyager);
                    project_root = Some(current.clone());
                }
                (false, Some(parsed)) => {
                    check_committed_secret_hygiene(&parsed, &candidate_pyproject)?;
                    project_raw = Some(parsed);
                    project_config_path = Some(candidate_pyproject);
                    project_root = Some(current.clone());
                }
                (false, None) => {}
            }
        }

        let at_home = home.is_some_and(|home| same_path(&current, home));
        // Stop walking upward once we hit a project config file, the git repository
        // root, the user's home directory, or a filesystem boundary.
        if project_config_path.is_some() || current.join(".git").exists() {
            break;
        }
        if at_home {
            if let Some(skipped) = find_config_above(&current) {
                warnings.push(format!(
                    "CONFIG_DISCOVERY_STOPPED_AT_HOME: skipping '{}' because upward discovery stops at HOME; run from the project directory",
                    skipped.display()
                ));
            }
            break;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current {
            break;
        }
        if !same_filesystem(&current, parent) {
            if let Some(skipped) = find_config_above(&current) {
                warnings.push(format!(
                    "CONFIG_DISCOVERY_FILESYSTEM_BOUNDARY: skipping '{}' because upward discovery stops at a filesystem boundary; run from the project directory",
                    skipped.display()
                ));
            }
            break;
        }
        current = parent.to_path_buf();
    }

    Ok(DiscoveredProject {
        project_root,
        project_config_path,
        project_raw,
        local_config_path,
        local_raw,
        local_is_committed,
    })
}

fn parse_optimize_env(raw: &str) -> Result<(bool, String)> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok((true, "standard".to_string())),
        "0" | "false" | "no" | "off" | "none" => Ok((false, "none".to_string())),
        "standard" => Ok((true, "standard".to_string())),
        "aggressive" => Ok((true, "aggressive".to_string())),
        other => Err(Error::ConfigError(format!(
            "Invalid VOYAGER_OPTIMIZE value '{other}'; expected true/false/1/0/none/standard/aggressive"
        ))),
    }
}

fn resolve_relative_to_root(root: Option<&Path>, path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        return path;
    }
    match root {
        Some(r) => r.join(path),
        None => path,
    }
}

/// Environment variable names a committed profile may read without an explicit trust record.
fn committed_env_name_allowed(name: &str) -> bool {
    if name.ends_with("_URI") || name.ends_with("_URL") || name.ends_with("_DSN") {
        return false;
    }
    if matches!(
        name,
        "VOYAGER_PASSWORD"
            | "NEO4J_PASSWORD"
            | "MEMGRAPH_PASSWORD"
            | "FALKORDB_PASSWORD"
            | "PGPASSWORD"
            | "POSTGRES_PASSWORD"
            | "AGE_PASSWORD"
    ) {
        return true;
    }
    if let Some(middle) = name
        .strip_prefix("VOYAGER_")
        .and_then(|rest| rest.strip_suffix("_PASSWORD"))
    {
        return !middle.is_empty()
            && middle
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    }
    false
}

/// Resolves a path that may not exist yet by canonicalizing its nearest existing ancestor.
fn canonicalize_allow_missing(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = fs::canonicalize(path) {
        return Some(canonical);
    }
    let mut suffix = Vec::new();
    let mut cursor = path;
    loop {
        let name = cursor.file_name()?.to_os_string();
        suffix.push(name);
        let parent = cursor.parent()?;
        if parent == cursor {
            return None;
        }
        if let Ok(canonical) = fs::canonicalize(parent) {
            let mut resolved = canonical;
            for name in suffix.iter().rev() {
                resolved.push(name);
            }
            return Some(resolved);
        }
        cursor = parent;
    }
}

fn check_committed_migrations_paths(
    project_root: Option<&Path>,
    directory: Option<&Path>,
    sum_file: Option<&Path>,
) -> Result<()> {
    let Some(root) = project_root else {
        return Ok(());
    };
    if directory.is_none() && sum_file.is_none() {
        return Ok(());
    }
    let canonical_root = fs::canonicalize(root).map_err(|err| {
        Error::ConfigError(format!(
            "Cannot resolve project root '{}': {err}",
            root.display()
        ))
    })?;
    for (field, value) in [
        ("migrations.directory", directory),
        ("migrations.sum_file", sum_file),
    ] {
        let Some(value) = value else {
            continue;
        };
        let resolved = if value.is_absolute() {
            value.to_path_buf()
        } else {
            root.join(value)
        };
        let Some(canonical) = canonicalize_allow_missing(&resolved) else {
            return Err(Error::ConfigError(format!(
                "[{field}] '{}' cannot be resolved inside project root '{}'; move it inside the project or change the committed path",
                value.display(),
                root.display()
            )));
        };
        if !canonical.starts_with(&canonical_root) {
            return Err(Error::ConfigError(format!(
                "[{field}] '{}' resolves outside project root '{}'; move it inside the project or change the committed path",
                value.display(),
                root.display()
            )));
        }
    }
    Ok(())
}

fn lookup_env_layered(
    overrides: &BTreeMap<String, String>,
    env_file_vars: &BTreeMap<String, String>,
    ignore_process_env: bool,
    key: &str,
) -> Option<String> {
    if let Some(val) = overrides.get(key) {
        return Some(val.clone());
    }
    if !ignore_process_env && let Ok(val) = env::var(key) {
        return Some(val);
    }
    env_file_vars.get(key).cloned()
}

/// Discovers, parses, validates, and merges configuration across all precedence layers.
pub fn load_project_config(options: &ConfigLoadOptions) -> Result<ResolvedVoyagerConfig> {
    let start_dir = match &options.start_dir {
        Some(dir) => dir.clone(),
        None => env::current_dir().map_err(|err| {
            Error::ConfigError(format!("Cannot determine current directory: {err}"))
        })?,
    };

    let env_file_vars = match &options.env_file {
        Some(path) => parse_env_file(path)?,
        None => BTreeMap::new(),
    };

    let mut warnings = Vec::new();
    let mut merged = RawVoyagerConfig::default();
    let mut sources = ConfigSources {
        env_file: options.env_file.clone(),
        ..ConfigSources::default()
    };

    // Layer 1 (lowest file layer): ~/.config/voyager/config.toml
    let user_cfg_path = options
        .user_config_path
        .clone()
        .or_else(default_user_config_path);
    let mut user_profiles: BTreeMap<String, RawProfileSection> = BTreeMap::new();
    if let Some(path) = user_cfg_path
        && path.is_file()
    {
        let text = fs::read_to_string(&path).map_err(|err| {
            Error::ConfigError(format!("Cannot read '{}': {err}", path.display()))
        })?;
        let user_raw = parse_voyager_toml_str(&text, &path)?;
        user_profiles = user_raw.profiles.clone();
        merge_raw_config(&mut merged, user_raw);
        sources.user_config = Some(path);
    }

    // Layer 2 & 3: project config (voyager.toml or pyproject.toml [tool.voyager]) and .voyager.local.toml
    let discovered = discover_project_layers(&start_dir, &mut warnings)?;
    let local_is_committed = discovered.local_is_committed;
    let mut mig_dir_from_committed = false;
    let mut mig_sum_from_committed = false;

    let project_profiles = discovered
        .project_raw
        .as_ref()
        .map(|r| r.profiles.clone())
        .unwrap_or_default();
    if let Some(project_raw) = discovered.project_raw {
        if let Some(m) = &project_raw.migrations {
            if m.directory.is_some() {
                mig_dir_from_committed = true;
            }
            if m.sum_file.is_some() {
                mig_sum_from_committed = true;
            }
        }
        merge_raw_config(&mut merged, project_raw);
    }
    sources.project_config = discovered.project_config_path;

    let local_profiles = discovered
        .local_raw
        .as_ref()
        .map(|r| r.profiles.clone())
        .unwrap_or_default();
    if let Some(local_raw) = discovered.local_raw {
        if let Some(m) = &local_raw.migrations {
            if m.directory.is_some() {
                mig_dir_from_committed = local_is_committed;
            }
            if m.sum_file.is_some() {
                mig_sum_from_committed = local_is_committed;
            }
        }
        merge_raw_config(&mut merged, local_raw);
    }
    sources.local_config = discovered.local_config_path;

    let project_root = discovered.project_root;

    // Collect committed password_env (bound per-profile to its committed URI target) from the
    // effective merged profiles whose winning value originated from a committed layer
    // (`voyager.toml`, `pyproject.toml`, or a tracked / indeterminate `.voyager.local.toml`).
    let mut committed_env_bindings: Vec<TrustedEnvBinding> = merged
        .profiles
        .iter()
        .filter_map(|(name, merged_prof)| {
            let env_name = merged_prof.password_env.as_deref()?.trim();
            if env_name.is_empty() {
                return None;
            }
            let from_untracked_local = !local_is_committed
                && local_profiles
                    .get(name)
                    .and_then(|p| p.password_env.as_ref())
                    .is_some();
            if from_untracked_local {
                return None;
            }
            let from_committed_local = local_is_committed
                && local_profiles
                    .get(name)
                    .and_then(|p| p.password_env.as_ref())
                    .is_some();
            let from_project = project_profiles
                .get(name)
                .and_then(|p| p.password_env.as_ref())
                .is_some();
            if from_committed_local || from_project {
                let committed_uri = if local_is_committed {
                    local_profiles
                        .get(name)
                        .and_then(|p| p.uri.as_deref())
                        .or_else(|| project_profiles.get(name).and_then(|p| p.uri.as_deref()))
                } else {
                    project_profiles.get(name).and_then(|p| p.uri.as_deref())
                };
                Some(TrustedEnvBinding {
                    profile: name.clone(),
                    password_env: env_name.to_string(),
                    uri_target: committed_uri.map(committed_uri_target),
                })
            } else {
                None
            }
        })
        .collect();
    committed_env_bindings.sort_by(|a, b| {
        a.profile
            .cmp(&b.profile)
            .then_with(|| a.password_env.cmp(&b.password_env))
    });
    let mut committed_password_env: Vec<String> = committed_env_bindings
        .iter()
        .map(|b| b.password_env.clone())
        .collect();
    committed_password_env.sort();
    committed_password_env.dedup();

    // Resolve sections with defaults. Note: trust store lookup here reads only `trusted.toml`
    // without hashing project files; full trust digest verification runs only on `voyager trust`
    // and right before `schema_command` executes.
    let raw_proj = merged.project.unwrap_or_default();
    let trust_root = project_root.as_deref().unwrap_or(&start_dir);
    let trusted_entry = trusted_project_entry(trust_root, options.trust_file_path.as_deref())?;
    let schema_command_trusted = raw_proj.schema_command.as_deref().is_some_and(|cmd| {
        trusted_entry
            .as_ref()
            .is_some_and(|entry| entry.command == redact_command(cmd) && !entry.sha256.is_empty())
    });
    let project = ProjectSection {
        name: raw_proj.name,
        default_profile: raw_proj.default_profile,
        schema_command: raw_proj.schema_command,
        schema_command_trusted,
    };

    if !options.allow_untrusted_committed_env {
        let trusted_bindings = trusted_entry
            .as_ref()
            .map(|entry| entry.env_bindings.as_slice())
            .unwrap_or_default();
        for binding in &committed_env_bindings {
            if committed_env_name_allowed(&binding.password_env)
                || options.password_env.as_deref() == Some(binding.password_env.as_str())
            {
                continue;
            }
            let exact_match = trusted_bindings.iter().any(|trusted| {
                trusted.profile == binding.profile
                    && trusted.password_env == binding.password_env
                    && trusted.uri_target == binding.uri_target
            });
            if !exact_match {
                let uri_changed = trusted_bindings.iter().any(|trusted| {
                    trusted.profile == binding.profile
                        && trusted.password_env == binding.password_env
                }) || trusted_entry.as_ref().is_some_and(|entry| {
                    entry.allowed_env.iter().any(|a| a == &binding.password_env)
                });
                let profile = &binding.profile;
                let env_name = &binding.password_env;
                if uri_changed {
                    return Err(Error::ConfigError(format!(
                        "Committed profile '{profile}' URI changed since `voyager trust` approved password_env '{env_name}'; run `voyager trust` again or pass --password-env {env_name}"
                    )));
                }
                return Err(Error::ConfigError(format!(
                    "Committed profile '{profile}' password_env '{env_name}' is not allowed; use VOYAGER_PASSWORD, VOYAGER_<NAME>_PASSWORD, NEO4J_PASSWORD, MEMGRAPH_PASSWORD, FALKORDB_PASSWORD, PGPASSWORD, POSTGRES_PASSWORD, or AGE_PASSWORD, run `voyager trust` to allow it, or pass --password-env {env_name}"
                )));
            }
        }
    }

    let raw_mig = merged.migrations.unwrap_or_default();
    // Explicit CLI overrides (such as `--dir`) apply before committed-path containment checks.
    if options.migrations_dir.is_some() {
        mig_dir_from_committed = false;
    }
    if options.sum_file.is_some() {
        mig_sum_from_committed = false;
    }
    let committed_dir_to_check = if mig_dir_from_committed {
        raw_mig.directory.as_deref()
    } else {
        None
    };
    let committed_sum_to_check = if mig_sum_from_committed {
        raw_mig.sum_file.as_deref()
    } else {
        None
    };
    if let Err(err) = check_committed_migrations_paths(
        project_root.as_deref(),
        committed_dir_to_check,
        committed_sum_to_check,
    ) {
        if options.allow_outside_committed_paths {
            warnings.push(err.to_string());
        } else {
            return Err(err);
        }
    }

    let lock_ttl_seconds = raw_mig
        .lock_ttl_seconds
        .unwrap_or(DEFAULT_CONFIG_LOCK_TTL_SECONDS);
    if lock_ttl_seconds < MIN_CONFIG_LOCK_TTL_SECONDS {
        return Err(Error::ConfigError(format!(
            "Invalid [migrations] lock_ttl_seconds {lock_ttl_seconds}: must be at least {MIN_CONFIG_LOCK_TTL_SECONDS} seconds"
        )));
    }
    let resolved_mig_dir = match &options.migrations_dir {
        Some(cli_dir) => cli_dir.clone(),
        None => resolve_relative_to_root(
            project_root.as_deref(),
            raw_mig
                .directory
                .unwrap_or_else(|| PathBuf::from("migrations")),
        ),
    };
    let resolved_sum_file = match &options.sum_file {
        Some(cli_sum) => Some(cli_sum.clone()),
        None => raw_mig
            .sum_file
            .map(|p| resolve_relative_to_root(project_root.as_deref(), p)),
    };
    let migrations = MigrationsSection {
        directory: resolved_mig_dir,
        sum_file: resolved_sum_file,
        default_target: raw_mig.default_target,
        lock_ttl_seconds,
    };

    let raw_def = merged.defaults.unwrap_or_default();
    let has_explicit_opt_level = raw_def.optimization_level.is_some();
    let defaults_dialect_in_file = raw_def.dialect.is_some();
    let mut defaults = DefaultsSection {
        dialect: raw_def
            .dialect
            .unwrap_or_else(|| "cypher".to_string())
            .to_ascii_lowercase(),
        limit: raw_def.limit.unwrap_or(DEFAULT_CONFIG_LIMIT),
        optimize: raw_def.optimize.unwrap_or(true),
        optimization_level: raw_def
            .optimization_level
            .unwrap_or_else(|| "standard".to_string())
            .to_ascii_lowercase(),
        enable_identity_map: raw_def.enable_identity_map.unwrap_or(true),
        sample_size: raw_def.sample_size.unwrap_or(DEFAULT_CONFIG_SAMPLE_SIZE),
    };
    if !defaults.optimize && !has_explicit_opt_level {
        defaults.optimization_level = "none".to_string();
    }
    // The optimiser only understands these three names; an unknown value would otherwise be
    // echoed by `config show` and silently treated as `standard` by the compiler.
    if !matches!(
        defaults.optimization_level.as_str(),
        "none" | "standard" | "aggressive"
    ) {
        return Err(Error::ConfigError(format!(
            "Invalid [defaults] optimization_level '{}'; expected 'none', 'standard' or 'aggressive'",
            defaults.optimization_level
        )));
    }

    let raw_ui = merged.ui.unwrap_or_default();
    let mut ui = UiSection {
        color: raw_ui.color.unwrap_or(true),
        format: raw_ui
            .format
            .unwrap_or_else(|| "text".to_string())
            .to_ascii_lowercase(),
    };
    if !matches!(ui.format.as_str(), "text" | "json") {
        return Err(Error::ConfigError(format!(
            "Invalid [ui] format '{}'; expected 'text' or 'json'",
            ui.format
        )));
    }

    let raw_shell = merged.shell.unwrap_or_default();
    let shell = ShellSection {
        auto_refresh: raw_shell.auto_refresh.unwrap_or(false),
        datatypes: raw_shell.datatypes.unwrap_or(true),
    };

    let raw_cg = merged.codegen.unwrap_or_default();
    let codegen = CodegenSection {
        output_dir: raw_cg
            .output_dir
            .map(|p| resolve_relative_to_root(project_root.as_deref(), p)),
        language: raw_cg.language,
        target: raw_cg.target,
    };

    // Merge profile safety booleans strictest-wins across file layers:
    // - read_only / protected: true anywhere in file layers wins
    // - allow_destructive / allow_unsupported: every file layer that sets them must agree on true
    let mut project_only_allow_destructive: BTreeMap<String, bool> = BTreeMap::new();
    let mut project_only_allow_unsupported: BTreeMap<String, bool> = BTreeMap::new();
    let profiles: BTreeMap<String, ProfileConfig> = merged
        .profiles
        .into_iter()
        .map(|(name, raw)| {
            let u = user_profiles.get(&name);
            let p = project_profiles.get(&name);
            let l = local_profiles.get(&name);
            let layers = [u, p, l];

            let mut prof = ProfileConfig::from_raw(raw);
            prof.read_only = layers
                .iter()
                .flatten()
                .any(|layer| layer.read_only == Some(true));
            prof.protected = layers
                .iter()
                .flatten()
                .any(|layer| layer.protected == Some(true));

            let dest_vals: Vec<bool> = layers
                .iter()
                .flatten()
                .filter_map(|layer| layer.allow_destructive)
                .collect();
            prof.allow_destructive = !dest_vals.is_empty() && dest_vals.iter().all(|&v| v);

            let unsup_vals: Vec<bool> = layers
                .iter()
                .flatten()
                .filter_map(|layer| layer.allow_unsupported)
                .collect();
            prof.allow_unsupported = !unsup_vals.is_empty() && unsup_vals.iter().all(|&v| v);

            let untracked_local_dest =
                !local_is_committed && l.and_then(|x| x.allow_destructive) == Some(true);
            let untracked_local_unsup =
                !local_is_committed && l.and_then(|x| x.allow_unsupported) == Some(true);
            let committed_dest = p.and_then(|x| x.allow_destructive) == Some(true)
                || (local_is_committed && l.and_then(|x| x.allow_destructive) == Some(true));
            let committed_unsup = p.and_then(|x| x.allow_unsupported) == Some(true)
                || (local_is_committed && l.and_then(|x| x.allow_unsupported) == Some(true));
            let proj_dest_only = prof.allow_destructive
                && committed_dest
                && u.and_then(|x| x.allow_destructive) != Some(true)
                && !untracked_local_dest;
            let proj_unsup_only = prof.allow_unsupported
                && committed_unsup
                && u.and_then(|x| x.allow_unsupported) != Some(true)
                && !untracked_local_unsup;
            project_only_allow_destructive.insert(name.clone(), proj_dest_only);
            project_only_allow_unsupported.insert(name.clone(), proj_unsup_only);

            (name, prof)
        })
        .collect();

    // Layer 4: Environment variables
    let env_profile = lookup_env_layered(
        &options.env_overrides,
        &env_file_vars,
        options.ignore_process_env,
        "VOYAGER_PROFILE",
    )
    .filter(|s| !s.trim().is_empty());
    let env_uri = lookup_env_layered(
        &options.env_overrides,
        &env_file_vars,
        options.ignore_process_env,
        "VOYAGER_URI",
    )
    .filter(|s| !s.trim().is_empty());
    let env_dialect = lookup_env_layered(
        &options.env_overrides,
        &env_file_vars,
        options.ignore_process_env,
        "VOYAGER_DIALECT",
    )
    .filter(|s| !s.trim().is_empty())
    .map(|s| s.to_ascii_lowercase());
    let env_optimize = lookup_env_layered(
        &options.env_overrides,
        &env_file_vars,
        options.ignore_process_env,
        "VOYAGER_OPTIMIZE",
    )
    .filter(|s| !s.trim().is_empty());
    let env_no_color = lookup_env_layered(
        &options.env_overrides,
        &env_file_vars,
        options.ignore_process_env,
        "NO_COLOR",
    )
    .is_some_and(|s| !s.is_empty());

    if let Some(d) = &env_dialect {
        defaults.dialect = d.clone();
    }
    let defaults_dialect_explicit = defaults_dialect_in_file || env_dialect.is_some();
    if let Some(opt_raw) = env_optimize {
        let (opt, level) = parse_optimize_env(&opt_raw)?;
        defaults.optimize = opt;
        defaults.optimization_level = level;
    }
    if env_no_color {
        ui.color = false;
    }

    // Active profile selection: CLI --profile > VOYAGER_PROFILE > project.default_profile > "default" (if present)
    let explicit_profile_request = options.profile.clone().or(env_profile);
    let active_profile_name = explicit_profile_request
        .clone()
        .or_else(|| project.default_profile.clone())
        .or_else(|| {
            if profiles.contains_key("default") {
                Some("default".to_string())
            } else {
                None
            }
        });

    let active_profile_obj = match &active_profile_name {
        Some(name) => {
            let found = profiles.get(name).cloned();
            if found.is_none()
                && (explicit_profile_request.is_some() || project.default_profile.is_some())
            {
                let available = if profiles.is_empty() {
                    "(none)".to_string()
                } else {
                    profiles.keys().cloned().collect::<Vec<_>>().join(", ")
                };
                return Err(Error::ConfigError(format!(
                    "Unknown profile '{name}'; available profiles: {available}"
                )));
            }
            found
        }
        None => None,
    };

    // Layer 5: CLI overrides > explicit profile > env vars > active profile > defaults
    let prof = active_profile_obj.unwrap_or_default();
    let effective_uri = options.uri.clone().or_else(|| {
        if explicit_profile_request.is_some() {
            prof.uri.clone().or(env_uri.clone())
        } else {
            env_uri.clone().or(prof.uri.clone())
        }
    });
    let effective_dialect = options
        .dialect
        .clone()
        .map(|s| s.to_ascii_lowercase())
        .or(env_dialect)
        .or_else(|| prof.dialect.map(|s| s.to_ascii_lowercase()))
        .unwrap_or_else(|| defaults.dialect.clone());

    let mut effective_optimize = options.optimize.unwrap_or(defaults.optimize);
    let mut effective_opt_level = options
        .optimization_level
        .clone()
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_else(|| defaults.optimization_level.clone());
    if options.optimize == Some(false) && options.optimization_level.is_none() {
        effective_opt_level = "none".to_string();
    } else if options.optimization_level.as_deref() == Some("none") && options.optimize.is_none() {
        effective_optimize = false;
    }

    let uri_from_profile = options.uri.is_none()
        && prof.uri.is_some()
        && effective_uri.as_deref() == prof.uri.as_deref()
        && (explicit_profile_request.is_some() || env_uri.is_none());
    // Profile credentials belong to the profile's own URI. When `--uri` or
    // `VOYAGER_URI` selects the target, its userinfo is the credential source and
    // profile credentials must never be sent to that other host.
    let profile_username = uri_from_profile.then_some(prof.username).flatten();
    let profile_password_env = uri_from_profile.then_some(prof.password_env).flatten();
    let profile_password = uri_from_profile.then_some(prof.password).flatten();

    let effective = EffectiveSettings {
        profile: active_profile_name.clone(),
        uri: effective_uri,
        uri_from_profile,
        username: options.username.clone().or(profile_username),
        password_env: options.password_env.clone().or(profile_password_env),
        password: profile_password,
        dialect: effective_dialect,
        graph_name: options.graph_name.clone().or(prof.graph_name),
        database: options.database.clone().or(prof.database),
        read_only: options.read_only.unwrap_or(prof.read_only),
        protected: options.protected.unwrap_or(prof.protected),
        allow_destructive: options.allow_destructive.unwrap_or(prof.allow_destructive),
        allow_unsupported: options.allow_unsupported.unwrap_or(prof.allow_unsupported),
        limit: defaults.limit,
        optimize: effective_optimize,
        optimization_level: effective_opt_level,
        color: ui.color,
        format: ui.format.clone(),
    };

    let project_allow_destructive_only = options.allow_destructive.is_none()
        && effective.allow_destructive
        && active_profile_name
            .as_ref()
            .and_then(|n| project_only_allow_destructive.get(n))
            .copied()
            .unwrap_or(false);
    let project_allow_unsupported_only = options.allow_unsupported.is_none()
        && effective.allow_unsupported
        && active_profile_name
            .as_ref()
            .and_then(|n| project_only_allow_unsupported.get(n))
            .copied()
            .unwrap_or(false);

    if project_allow_destructive_only && let Some(ref prof_name) = active_profile_name {
        warnings.push(format!(
            "Profile '{prof_name}' enables allow_destructive=true solely via project config; review migration plan output carefully"
        ));
    }
    if project_allow_unsupported_only && let Some(ref prof_name) = active_profile_name {
        warnings.push(format!(
            "Profile '{prof_name}' enables allow_unsupported=true solely via project config; skipped statements will be reported"
        ));
    }

    Ok(ResolvedVoyagerConfig {
        project_root,
        sources,
        active_profile: active_profile_name,
        effective,
        project,
        migrations,
        defaults,
        defaults_dialect_explicit,
        ui,
        shell,
        codegen,
        profiles,
        warnings,
        project_allow_destructive_only,
        project_allow_unsupported_only,
        committed_password_env,
        committed_env_bindings,
        env_file_vars,
        env_overrides: options.env_overrides.clone(),
        ignore_process_env: options.ignore_process_env,
    })
}

fn canonical_root_string(project_root: &Path) -> String {
    let resolved = fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    resolved.to_string_lossy().into_owned()
}

fn read_trust_store(trust_path: &Path) -> Result<TrustedStore> {
    if !trust_path.is_file() {
        return Ok(TrustedStore::default());
    }
    let content = fs::read_to_string(trust_path).map_err(|err| {
        Error::ConfigError(format!(
            "Cannot read trust store '{}': {err}",
            trust_path.display()
        ))
    })?;
    toml::from_str::<TrustedStore>(&content).map_err(|err| {
        Error::ConfigError(format!(
            "Invalid trust store '{}': {}",
            trust_path.display(),
            format_toml_error(&err, Some(&content))
        ))
    })
}

fn write_trust_store(trust_path: &Path, store: &TrustedStore) -> Result<()> {
    let parent = trust_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }

    let body = toml::to_string_pretty(store)
        .map_err(|err| Error::ConfigError(format!("Cannot serialize trust store: {err}")))?;

    let mut file = AtomicFile::create(trust_path, Some(0o600)).map_err(Error::IoError)?;
    // The trust store records credential approvals, so a previous file with a wider mode never
    // keeps it: the committed file is always mode 0600.
    file.force_mode(0o600);
    file.write_all(body.as_bytes()).map_err(Error::IoError)?;
    file.commit().map_err(Error::IoError)
}

/// Streaming atomic file writer: a sibling temporary file, `fsync`, then a rename.
///
/// The CLI's command output files go through this type, either directly through
/// [`write_file_atomic`] or through the streaming [`AtomicFile`] API used by `fmt`,
/// `exec --output`, and shell exports. The interactive shell's history file is the one
/// exception: reedline's `FileBackedHistory` writes it and sets mode 0600.
///
/// Existing symlinks are followed so the link survives, an existing target's permissions are
/// preserved, and a read-only target is refused. On Unix, `new_file_mode` sets the permissions
/// of a target that does not exist yet; an existing target always keeps its own permissions.
/// Dropping a writer without committing removes the temporary file and leaves the target
/// untouched.
pub struct AtomicFile {
    writer: std::io::BufWriter<fs::File>,
    temp: PathBuf,
    target: PathBuf,
    permissions: Option<fs::Permissions>,
    committed: bool,
}

impl AtomicFile {
    /// Opens a streaming atomic writer for `path`.
    pub fn create(path: &Path, new_file_mode: Option<u32>) -> std::io::Result<Self> {
        #[cfg(not(unix))]
        let _ = new_file_mode;
        static SEQUENCE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

        let raw = path.to_string_lossy();
        if path.as_os_str().is_empty() || raw.ends_with(['/', '\\']) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{} is not a regular file", path.display()),
            ));
        }

        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                if let Err(error) = fs::metadata(path) {
                    if error.kind() == std::io::ErrorKind::NotFound {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::InvalidInput,
                            format!("{} is a dangling symlink", path.display()),
                        ));
                    }
                    return Err(error);
                }
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }

        // Write through an existing symlink so the link itself survives and only its target changes.
        let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
        let permissions = match fs::metadata(&target) {
            Ok(metadata) => {
                if !metadata.is_file() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("{} is not a regular file", target.display()),
                    ));
                }
                if metadata.permissions().readonly() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::PermissionDenied,
                        format!("{} is read-only", target.display()),
                    ));
                }
                Some(metadata.permissions())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };

        let parent = target
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let parent_metadata = fs::metadata(parent).map_err(|error| {
            std::io::Error::new(
                error.kind(),
                format!(
                    "{} is not a usable output directory: {error}",
                    parent.display()
                ),
            )
        })?;
        if !parent_metadata.is_dir() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("{} is not a directory", parent.display()),
            ));
        }

        let name = target
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "voyager-output".to_string());
        let sequence = SEQUENCE.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let temp = parent.join(format!(
            ".{name}.voyager-tmp-{}-{sequence}",
            std::process::id()
        ));

        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            if let Some(mode) = new_file_mode {
                options.mode(mode);
            }
        }
        let file = options.open(&temp)?;
        Ok(Self {
            writer: std::io::BufWriter::new(file),
            temp,
            target,
            permissions,
            committed: false,
        })
    }

    /// Overrides the permissions of the committed file, including when the target already
    /// exists with a different mode.
    ///
    /// [`Self::create`] preserves an existing target's permissions; secret files such as the
    /// trust store use this to keep mode `0600` instead of inheriting a wider mode.
    pub fn force_mode(&mut self, mode: u32) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            self.permissions = Some(fs::Permissions::from_mode(mode));
        }
        #[cfg(not(unix))]
        let _ = mode;
    }

    /// Writes bytes to the temporary file.
    pub fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::Write as _;
        self.writer.write_all(bytes)
    }

    /// Flushes buffered bytes to the temporary file.
    pub fn flush(&mut self) -> std::io::Result<()> {
        use std::io::Write as _;
        self.writer.flush()
    }

    /// Flushes, syncs, restores permissions, and renames the temporary file over the target.
    pub fn commit(&mut self) -> std::io::Result<()> {
        use std::io::Write as _;
        self.writer.flush()?;
        self.writer.get_ref().sync_all()?;
        if let Some(permissions) = self.permissions.clone() {
            fs::set_permissions(&self.temp, permissions)?;
        }
        match fs::symlink_metadata(&self.target) {
            Ok(metadata) => {
                if metadata.file_type().is_symlink() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("{} is a symlink", self.target.display()),
                    ));
                }
                if !metadata.file_type().is_file() {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        format!("{} is not a regular file", self.target.display()),
                    ));
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        fs::rename(&self.temp, &self.target)?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for AtomicFile {
    fn drop(&mut self) {
        if !self.committed {
            let _ = fs::remove_file(&self.temp);
        }
    }
}

/// Writes `bytes` to `path` through [`AtomicFile`].
pub fn write_file_atomic(
    path: &Path,
    bytes: &[u8],
    new_file_mode: Option<u32>,
) -> std::io::Result<()> {
    let mut file = AtomicFile::create(path, new_file_mode)?;
    file.write_all(bytes)?;
    file.commit()
}

const MAX_TRUSTED_INPUT_BYTES: u64 = 1024 * 1024;

#[derive(Debug, Clone)]
struct ShellToken {
    text: String,
    is_operator: bool,
    unquoted_glob: bool,
}

fn is_shell_operator_start(ch: char) -> bool {
    matches!(ch, ';' | '&' | '|' | '(' | ')' | '<' | '>' | '\n')
}

fn parse_shell_command_words(command: &str) -> Result<Vec<ShellToken>> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut has_token = false;
    let mut unquoted_glob = false;
    let mut chars = command.chars().peekable();

    let flush_current = |tokens: &mut Vec<ShellToken>,
                         current: &mut String,
                         has_token: &mut bool,
                         glob: &mut bool| {
        if *has_token {
            tokens.push(ShellToken {
                text: std::mem::take(current),
                is_operator: false,
                unquoted_glob: *glob,
            });
            *has_token = false;
            *glob = false;
        }
    };

    while let Some(ch) = chars.next() {
        if ch == '\n' {
            flush_current(
                &mut tokens,
                &mut current,
                &mut has_token,
                &mut unquoted_glob,
            );
            tokens.push(ShellToken {
                text: "\n".to_string(),
                is_operator: true,
                unquoted_glob: false,
            });
            continue;
        }
        if ch.is_whitespace() {
            flush_current(
                &mut tokens,
                &mut current,
                &mut has_token,
                &mut unquoted_glob,
            );
            continue;
        }
        if is_shell_operator_start(ch) {
            flush_current(
                &mut tokens,
                &mut current,
                &mut has_token,
                &mut unquoted_glob,
            );
            let mut op = String::new();
            op.push(ch);
            if matches!(ch, '&' | '|' | '>' | '<')
                && let Some(&next) = chars.peek()
                && ((ch == '&' && (next == '&' || next == '>'))
                    || (ch == '|' && next == '|')
                    || (ch == '>' && (next == '>' || next == '&'))
                    || (ch == '<' && (next == '<' || next == '&')))
            {
                op.push(chars.next().unwrap_or_default());
            }
            tokens.push(ShellToken {
                text: op,
                is_operator: true,
                unquoted_glob: false,
            });
            continue;
        }
        if ch == '\'' {
            has_token = true;
            let mut closed = false;
            for next in chars.by_ref() {
                if next == '\'' {
                    closed = true;
                    break;
                }
                current.push(next);
            }
            if !closed {
                return Err(Error::ConfigError(
                    "Invalid schema_command: unterminated single quote".to_string(),
                ));
            }
            continue;
        }
        if ch == '"' {
            has_token = true;
            let mut closed = false;
            while let Some(next) = chars.next() {
                if next == '"' {
                    closed = true;
                    break;
                }
                if next == '\\' {
                    if let Some(&escaped) = chars.peek() {
                        if matches!(escaped, '"' | '\\' | '$' | '`' | '\n') {
                            chars.next();
                            if escaped != '\n' {
                                current.push(escaped);
                            }
                            continue;
                        }
                    }
                }
                current.push(next);
            }
            if !closed {
                return Err(Error::ConfigError(
                    "Invalid schema_command: unterminated double quote".to_string(),
                ));
            }
            continue;
        }
        #[cfg(not(windows))]
        if ch == '\\' {
            has_token = true;
            if let Some(escaped) = chars.next() {
                if escaped != '\n' {
                    current.push(escaped);
                }
            } else {
                current.push('\\');
            }
            continue;
        }
        if matches!(ch, '*' | '?') {
            unquoted_glob = true;
        }
        has_token = true;
        current.push(ch);
    }
    flush_current(
        &mut tokens,
        &mut current,
        &mut has_token,
        &mut unquoted_glob,
    );
    Ok(tokens)
}

fn is_env_assignment(token: &str) -> bool {
    let Some((key, _)) = token.split_once('=') else {
        return false;
    };
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn command_basename(cmd: &str) -> String {
    let file = Path::new(cmd)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(cmd);
    let lower = file.to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

fn is_python_command(name: &str) -> bool {
    name == "python"
        || name == "py"
        || (name.starts_with("python3")
            && name["python3".len()..]
                .chars()
                .all(|c| c == '.' || c.is_ascii_digit()))
}

fn glob_segment_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let mut dp = vec![vec![false; t.len() + 1]; p.len() + 1];
    dp[0][0] = true;
    for i in 1..=p.len() {
        if p[i - 1] == '*' {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=p.len() {
        for j in 1..=t.len() {
            if p[i - 1] == '*' {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if p[i - 1] == '?' || p[i - 1] == t[j - 1] {
                dp[i][j] = dp[i - 1][j - 1];
            }
        }
    }
    dp[p.len()][t.len()]
}

fn glob_components_match(pattern_parts: &[&str], path_parts: &[&str]) -> bool {
    let mut dp = vec![vec![false; path_parts.len() + 1]; pattern_parts.len() + 1];
    dp[0][0] = true;
    for i in 1..=pattern_parts.len() {
        if pattern_parts[i - 1] == "**" {
            dp[i][0] = dp[i - 1][0];
        }
    }
    for i in 1..=pattern_parts.len() {
        for j in 1..=path_parts.len() {
            if pattern_parts[i - 1] == "**" {
                dp[i][j] = dp[i - 1][j] || dp[i][j - 1];
            } else if glob_segment_matches(pattern_parts[i - 1], path_parts[j - 1]) {
                dp[i][j] = dp[i - 1][j - 1];
            }
        }
    }
    dp[pattern_parts.len()][path_parts.len()]
}

fn read_trusted_file_bytes(
    project_root: &Path,
    canonical_root: &Path,
    path: &Path,
    role: &str,
) -> Result<Option<(String, Vec<u8>)>> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        // An argument that cannot name an existing file (missing, a path through a
        // regular file, or a name the platform rejects, such as `{"a":1}` on
        // Windows) is not a trusted input file.
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound
                    | std::io::ErrorKind::NotADirectory
                    | std::io::ErrorKind::InvalidFilename
            ) =>
        {
            return Ok(None);
        }
        Err(err) => {
            return Err(Error::ConfigError(format!(
                "Cannot inspect {role} '{}': {err}",
                path.display()
            )));
        }
    };
    let canonical = match fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(err) => {
            if meta.file_type().is_symlink() {
                return Err(Error::ConfigError(format!(
                    "Refusing to trust schema_command: {role} '{}' is a broken symlink ({err})",
                    path.display()
                )));
            }
            return Ok(None);
        }
    };
    if !canonical.starts_with(canonical_root) {
        let target_is_file = fs::metadata(&canonical).is_ok_and(|m| m.is_file());
        if meta.file_type().is_symlink() || target_is_file {
            return Err(Error::ConfigError(format!(
                "Refusing to trust schema_command: {role} '{}' resolves outside project root '{}'",
                path.display(),
                project_root.display()
            )));
        }
        return Ok(None);
    }
    let canonical_meta = fs::metadata(&canonical).map_err(|err| {
        Error::ConfigError(format!("Cannot inspect {role} '{}': {err}", path.display()))
    })?;
    if !canonical_meta.is_file() {
        return Ok(None);
    }
    if canonical_meta.len() > MAX_TRUSTED_INPUT_BYTES {
        return Err(Error::ConfigError(format!(
            "Refusing to trust schema_command: {role} '{}' exceeds the 1 MiB size limit ({} bytes)",
            path.display(),
            canonical_meta.len()
        )));
    }
    let relative = canonical
        .strip_prefix(canonical_root)
        .map_err(|_| {
            Error::ConfigError(format!(
                "Refusing to trust schema_command: {role} '{}' resolves outside project root '{}'",
                path.display(),
                project_root.display()
            ))
        })?
        .to_string_lossy()
        .replace('\\', "/");
    if relative.is_empty() {
        return Ok(None);
    }
    let bytes = fs::read(&canonical).map_err(|err| {
        Error::ConfigError(format!("Cannot read {role} '{}': {err}", path.display()))
    })?;
    if bytes.len() as u64 > MAX_TRUSTED_INPUT_BYTES {
        return Err(Error::ConfigError(format!(
            "Refusing to trust schema_command: {role} '{}' exceeds the 1 MiB size limit ({} bytes)",
            path.display(),
            bytes.len()
        )));
    }
    Ok(Some((relative, bytes)))
}

fn collect_glob_matches(
    project_root: &Path,
    canonical_root: &Path,
    pattern: &str,
    inputs: &mut BTreeMap<String, String>,
) -> Result<()> {
    let normalized = pattern.replace('\\', "/");
    let raw_path = Path::new(&normalized);
    if raw_path.is_absolute()
        || raw_path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(Error::ConfigError(format!(
            "Refusing to trust schema_command: glob pattern '{pattern}' must stay inside project root '{}'",
            project_root.display()
        )));
    }
    let parts: Vec<&str> = normalized
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect();
    if parts.is_empty() {
        return Ok(());
    }
    let prefix_len = parts
        .iter()
        .position(|p| p.contains('*') || p.contains('?'))
        .unwrap_or(parts.len());
    let mut walk_root = project_root.to_path_buf();
    for part in &parts[..prefix_len] {
        walk_root.push(part);
    }
    if !walk_root.exists() {
        return Ok(());
    }
    let Ok(canonical_walk) = fs::canonicalize(&walk_root) else {
        return Err(Error::ConfigError(format!(
            "Refusing to trust schema_command: glob base '{}' cannot be resolved",
            walk_root.display()
        )));
    };
    if !canonical_walk.starts_with(canonical_root) {
        return Err(Error::ConfigError(format!(
            "Refusing to trust schema_command: glob pattern '{pattern}' resolves outside project root '{}'",
            project_root.display()
        )));
    }

    let mut stack = vec![walk_root];
    let mut visited = 0usize;
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut sorted: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|x| x.path())).collect();
        sorted.sort();
        for entry_path in sorted {
            visited += 1;
            if visited > 10_000 {
                return Err(Error::ConfigError(format!(
                    "Refusing to trust schema_command: glob pattern '{pattern}' matched too many entries"
                )));
            }
            let Ok(meta) = fs::symlink_metadata(&entry_path) else {
                continue;
            };
            if meta.is_dir() {
                if entry_path.file_name().and_then(|s| s.to_str()) != Some(".git") {
                    stack.push(entry_path);
                }
                continue;
            }
            let Ok(rel_from_proj) = entry_path.strip_prefix(project_root) else {
                continue;
            };
            let rel_norm = rel_from_proj.to_string_lossy().replace('\\', "/");
            let cand_parts: Vec<&str> = rel_norm.split('/').filter(|p| !p.is_empty()).collect();
            if glob_components_match(&parts, &cand_parts) {
                if let Some((rel, bytes)) = read_trusted_file_bytes(
                    project_root,
                    canonical_root,
                    &entry_path,
                    "glob match",
                )? {
                    inputs.insert(rel, sha256_prefixed(&bytes));
                }
            }
        }
    }
    Ok(())
}

fn add_candidate_path_input(
    project_root: &Path,
    canonical_root: &Path,
    raw: &str,
    role: &str,
    inputs: &mut BTreeMap<String, String>,
) -> Result<()> {
    if raw.is_empty() {
        return Ok(());
    }
    let path = Path::new(raw);
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        project_root.join(path)
    };
    if let Some((rel, bytes)) =
        read_trusted_file_bytes(project_root, canonical_root, &resolved, role)?
    {
        inputs.insert(rel, sha256_prefixed(&bytes));
        return Ok(());
    }
    // Also reject non-existent explicit `..` traversals that escape the project root.
    if !raw.starts_with('-')
        && path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        && let Some(canonical) = canonicalize_allow_missing(&resolved)
        && !canonical.starts_with(canonical_root)
    {
        return Err(Error::ConfigError(format!(
            "Refusing to trust schema_command: {role} '{raw}' resolves outside project root '{}'",
            project_root.display()
        )));
    }
    Ok(())
}

fn add_python_module_inputs(
    project_root: &Path,
    canonical_root: &Path,
    module: &str,
    inputs: &mut BTreeMap<String, String>,
) -> Result<()> {
    if module.is_empty() {
        return Ok(());
    }
    if module.contains('/') || module.contains('\\') || module.contains("..") {
        return Err(Error::ConfigError(format!(
            "Refusing to trust schema_command: invalid Python module name '{module}'"
        )));
    }
    let parts: Vec<&str> = module.split('.').filter(|p| !p.is_empty()).collect();
    if parts.is_empty() {
        return Ok(());
    }
    for base in [project_root.to_path_buf(), project_root.join("src")] {
        let mut dir_cursor = base.clone();
        for pkg in &parts[..parts.len().saturating_sub(1)] {
            dir_cursor.push(pkg);
            let init_py = dir_cursor.join("__init__.py");
            if let Some((rel, bytes)) =
                read_trusted_file_bytes(project_root, canonical_root, &init_py, "python module")?
            {
                inputs.insert(rel, sha256_prefixed(&bytes));
            }
        }
        let leaf = parts[parts.len() - 1];
        for candidate in [
            dir_cursor.join(format!("{leaf}.py")),
            dir_cursor.join(leaf).join("__init__.py"),
            dir_cursor.join(leaf).join("__main__.py"),
        ] {
            if let Some((rel, bytes)) =
                read_trusted_file_bytes(project_root, canonical_root, &candidate, "python module")?
            {
                inputs.insert(rel, sha256_prefixed(&bytes));
            }
        }
    }
    Ok(())
}

fn collect_command_tokens_inputs(
    project_root: &Path,
    canonical_root: &Path,
    command: &str,
    depth: usize,
    inputs: &mut BTreeMap<String, String>,
) -> Result<()> {
    let tokens = parse_shell_command_words(command)?;
    for segment in tokens.split(|tok| {
        tok.is_operator && matches!(tok.text.as_str(), ";" | "&&" | "||" | "|" | "&" | "\n")
    }) {
        // Filter out shell operators and output redirection targets (`>`, `>>`, `&>`, `>&`, `>|`).
        let mut words: Vec<&ShellToken> = Vec::new();
        let mut skip_redirect_target = false;
        for tok in segment {
            if tok.is_operator {
                if matches!(tok.text.as_str(), ">" | ">>" | "&>" | ">&") {
                    skip_redirect_target = true;
                } else if tok.text == "|" && skip_redirect_target {
                    // `>|` clobber redirection
                } else {
                    skip_redirect_target = false;
                }
            } else if skip_redirect_target {
                skip_redirect_target = false;
            } else {
                words.push(tok);
            }
        }
        let mut idx = 0usize;
        while idx < words.len() && is_env_assignment(&words[idx].text) {
            idx += 1;
        }
        while idx < words.len() {
            let b = command_basename(&words[idx].text);
            if b == "env" || b == "command" {
                idx += 1;
                while idx < words.len()
                    && (words[idx].text.starts_with('-') || is_env_assignment(&words[idx].text))
                {
                    if matches!(words[idx].text.as_str(), "-u" | "-C") {
                        idx += 2;
                    } else {
                        idx += 1;
                    }
                }
            } else {
                break;
            }
        }
        if idx >= words.len() {
            continue;
        }

        // Check command word itself when it is a path (contains `/` or `\`).
        let cmd_word = &words[idx].text;
        if cmd_word.contains('/') || cmd_word.contains('\\') {
            add_candidate_path_input(project_root, canonical_root, cmd_word, "command", inputs)?;
        }

        let mut runner_idx = idx;
        let mut runner_name = command_basename(&words[runner_idx].text);
        if runner_name == "uv"
            && words
                .get(runner_idx + 1)
                .is_some_and(|tok| tok.text == "run")
        {
            runner_idx += 2;
            while runner_idx < words.len() && words[runner_idx].text.starts_with('-') {
                let flag = words[runner_idx].text.as_str();
                if matches!(flag, "-m" | "--module") {
                    break;
                }
                if matches!(
                    flag,
                    "--directory"
                        | "--project"
                        | "--python"
                        | "-p"
                        | "--with"
                        | "--with-requirements"
                ) {
                    runner_idx += 2;
                } else {
                    runner_idx += 1;
                }
            }
            if runner_idx < words.len() {
                runner_name = command_basename(&words[runner_idx].text);
                // `uv run -m mod` has `-m` directly without `python`.
                if words[runner_idx].text == "-m" {
                    if let Some(mod_tok) = words.get(runner_idx + 1) {
                        add_python_module_inputs(
                            project_root,
                            canonical_root,
                            &mod_tok.text,
                            inputs,
                        )?;
                    }
                }
            }
        }

        if matches!(runner_name.as_str(), "make" | "gmake") {
            let mut explicit_makefile = false;
            let mut work_dir: Option<PathBuf> = None;
            let mut i = runner_idx + 1;
            while i < words.len() {
                let arg = words[i].text.as_str();
                if arg == "-f"
                    || arg == "--file"
                    || arg == "--makefile"
                    || arg.starts_with("--file=")
                    || arg.starts_with("--makefile=")
                {
                    explicit_makefile = true;
                } else if arg == "-C" || arg == "--directory" {
                    if let Some(dir_tok) = words.get(i + 1) {
                        work_dir = Some(PathBuf::from(&dir_tok.text));
                        i += 1;
                    }
                } else if let Some(dir) = arg.strip_prefix("--directory=") {
                    work_dir = Some(PathBuf::from(dir));
                }
                i += 1;
            }
            if !explicit_makefile {
                let base = match work_dir {
                    Some(rel) if rel.is_absolute() => rel,
                    Some(rel) => project_root.join(rel),
                    None => project_root.to_path_buf(),
                };
                for name in ["GNUmakefile", "makefile", "Makefile"] {
                    if let Some((rel, bytes)) = read_trusted_file_bytes(
                        project_root,
                        canonical_root,
                        &base.join(name),
                        "Makefile",
                    )? {
                        inputs.insert(rel, sha256_prefixed(&bytes));
                    }
                }
            }
        } else if runner_name == "just" {
            let mut explicit_justfile = false;
            let mut work_dir: Option<PathBuf> = None;
            let mut i = runner_idx + 1;
            while i < words.len() {
                let arg = words[i].text.as_str();
                if arg == "-f" || arg == "--justfile" || arg.starts_with("--justfile=") {
                    explicit_justfile = true;
                } else if arg == "-d" || arg == "--working-directory" {
                    if let Some(dir_tok) = words.get(i + 1) {
                        work_dir = Some(PathBuf::from(&dir_tok.text));
                        i += 1;
                    }
                } else if let Some(dir) = arg.strip_prefix("--working-directory=") {
                    work_dir = Some(PathBuf::from(dir));
                }
                i += 1;
            }
            if !explicit_justfile {
                let base = match work_dir {
                    Some(rel) if rel.is_absolute() => rel,
                    Some(rel) => project_root.join(rel),
                    None => project_root.to_path_buf(),
                };
                for name in ["justfile", "Justfile", ".justfile"] {
                    if let Some((rel, bytes)) = read_trusted_file_bytes(
                        project_root,
                        canonical_root,
                        &base.join(name),
                        "justfile",
                    )? {
                        inputs.insert(rel, sha256_prefixed(&bytes));
                    }
                }
            }
        } else if is_python_command(&runner_name) {
            let mut i = runner_idx + 1;
            while i < words.len() {
                let arg = words[i].text.as_str();
                if arg == "-m" {
                    if let Some(mod_tok) = words.get(i + 1) {
                        add_python_module_inputs(
                            project_root,
                            canonical_root,
                            &mod_tok.text,
                            inputs,
                        )?;
                        i += 1;
                    }
                } else if let Some(mod_name) = arg.strip_prefix("-m")
                    && !mod_name.is_empty()
                {
                    add_python_module_inputs(project_root, canonical_root, mod_name, inputs)?;
                }
                i += 1;
            }
        } else if matches!(runner_name.as_str(), "sh" | "bash" | "dash" | "zsh") && depth < 2 {
            let mut i = runner_idx + 1;
            while i < words.len() {
                let arg = words[i].text.as_str();
                let is_dash_c = arg == "-c"
                    || (arg.starts_with('-')
                        && !arg.starts_with("--")
                        && arg.chars().skip(1).all(|c| c.is_ascii_alphabetic())
                        && arg.contains('c'));
                if is_dash_c && let Some(inline_script) = words.get(i + 1) {
                    collect_command_tokens_inputs(
                        project_root,
                        canonical_root,
                        &inline_script.text,
                        depth + 1,
                        inputs,
                    )?;
                    i += 1;
                }
                i += 1;
            }
        }

        // Bind every argument file, `--flag=path` value, and unquoted glob match,
        // skipping output-file flags (`-o`, `--output`, `--out` and `=path` / `-opath` forms).
        let mut arg_i = idx + 1;
        while arg_i < words.len() {
            let tok = words[arg_i];
            let arg = tok.text.as_str();
            if matches!(arg, "-o" | "--output" | "--out") {
                arg_i += 2;
                continue;
            }
            if arg.starts_with("--output=")
                || arg.starts_with("--out=")
                || (arg.starts_with("-o") && arg.len() > 2)
            {
                arg_i += 1;
                continue;
            }
            if tok.unquoted_glob {
                collect_glob_matches(project_root, canonical_root, &tok.text, inputs)?;
            } else {
                add_candidate_path_input(
                    project_root,
                    canonical_root,
                    &tok.text,
                    "argument",
                    inputs,
                )?;
                if tok.text.starts_with('-')
                    && let Some((_, val)) = tok.text.split_once('=')
                {
                    add_candidate_path_input(
                        project_root,
                        canonical_root,
                        val,
                        "argument",
                        inputs,
                    )?;
                }
            }
            arg_i += 1;
        }
    }
    Ok(())
}

/// Collects the Voyager project config and every file `schema_command` names or runs.
fn collect_schema_command_inputs(project_root: &Path, command: &str) -> Result<Vec<TrustedInput>> {
    let canonical_root = fs::canonicalize(project_root).map_err(|err| {
        Error::ConfigError(format!(
            "Cannot resolve project root '{}': {err}",
            project_root.display()
        ))
    })?;
    let mut inputs: BTreeMap<String, String> = BTreeMap::new();

    if let Some((rel, bytes)) = read_trusted_file_bytes(
        project_root,
        &canonical_root,
        &project_root.join(VOYAGER_TOML_FILENAME),
        "project config",
    )? {
        inputs.insert(rel, sha256_prefixed(&bytes));
    }

    let pyproject_path = project_root.join(PYPROJECT_TOML_FILENAME);
    let pyproject_ignored_symlink = fs::symlink_metadata(&pyproject_path)
        .is_ok_and(|m| m.file_type().is_symlink())
        && fs::read_to_string(&pyproject_path)
            .ok()
            .and_then(|s| toml::from_str::<toml::Value>(&s).ok())
            .is_none_or(|doc| doc.get("tool").and_then(|t| t.get("voyager")).is_none());
    if !pyproject_ignored_symlink
        && let Some((_, bytes)) = read_trusted_file_bytes(
            project_root,
            &canonical_root,
            &pyproject_path,
            "pyproject.toml",
        )?
    {
        let content = String::from_utf8(bytes).map_err(|err| {
            Error::ConfigError(format!(
                "Invalid UTF-8 in '{}': {err}",
                pyproject_path.display()
            ))
        })?;
        let doc: toml::Value = toml::from_str(&content).map_err(|err| {
            Error::ConfigError(format!(
                "Invalid TOML in '{}': {}",
                pyproject_path.display(),
                format_toml_error(&err, Some(&content))
            ))
        })?;
        if let Some(voyager_val) = doc.get("tool").and_then(|tool| tool.get("voyager")) {
            let serialized = toml::to_string(voyager_val).map_err(|err| {
                Error::ConfigError(format!(
                    "Cannot serialize [tool.voyager] in '{}': {err}",
                    pyproject_path.display()
                ))
            })?;
            inputs.insert(
                "pyproject.toml#[tool.voyager]".to_string(),
                sha256_prefixed(serialized.as_bytes()),
            );
        }
    }

    // Include `.voyager.local.toml` in the trust digest if and only if it defines
    // `[project] schema_command`, independently of git tracking status or git availability.
    let local_path = project_root.join(VOYAGER_LOCAL_TOML_FILENAME);
    if let Some((rel, bytes)) =
        read_trusted_file_bytes(project_root, &canonical_root, &local_path, "local config")?
    {
        let sets_schema_cmd = String::from_utf8(bytes.clone())
            .ok()
            .and_then(|text| parse_voyager_toml_str(&text, &local_path).ok())
            .and_then(|cfg| cfg.project)
            .is_some_and(|proj| proj.schema_command.is_some());
        if sets_schema_cmd {
            inputs.insert(rel, sha256_prefixed(&bytes));
        }
    }

    if !command.trim().is_empty() {
        collect_command_tokens_inputs(project_root, &canonical_root, command, 0, &mut inputs)?;
    }

    Ok(inputs
        .into_iter()
        .map(|(path, sha256)| TrustedInput { path, sha256 })
        .collect())
}

fn trust_digest(command: &str, inputs: &[TrustedInput]) -> String {
    let mut material = String::from(command);
    material.push('\n');
    for input in inputs {
        material.push_str(&input.path);
        material.push('\0');
        material.push_str(&input.sha256);
        material.push('\n');
    }
    sha256_prefixed(material.as_bytes())
}

fn schema_command_digest(project_root: &Path, command: &str) -> Result<String> {
    let inputs = collect_schema_command_inputs(project_root, command)?;
    Ok(trust_digest(command, &inputs))
}

fn trusted_entry_for(
    project_root: &Path,
    command: &str,
    trust_file_path: Option<&Path>,
) -> Result<Option<TrustedCommandEntry>> {
    let Some(path) = trust_file_path
        .map(Path::to_path_buf)
        .or_else(default_trust_file_path)
    else {
        return Ok(None);
    };
    let store = read_trust_store(&path)?;
    let root_str = canonical_root_string(project_root);
    let digest = schema_command_digest(project_root, command)?;
    Ok(store
        .trusted
        .into_iter()
        .find(|entry| entry.project_root == root_str && entry.sha256 == digest))
}

fn describe_trust_mismatch_from_inputs(
    current: &[TrustedInput],
    entry: &TrustedCommandEntry,
) -> String {
    let old: BTreeMap<&str, &str> = entry
        .inputs
        .iter()
        .map(|input| (input.path.as_str(), input.sha256.as_str()))
        .collect();
    let new: BTreeMap<&str, &str> = current
        .iter()
        .map(|input| (input.path.as_str(), input.sha256.as_str()))
        .collect();
    let mut changes: Vec<String> = Vec::new();
    for (path, digest) in &new {
        match old.get(path) {
            Some(previous) if previous == digest => {}
            Some(_) => changes.push((*path).to_string()),
            None => changes.push(format!("{path} (new)")),
        }
    }
    for path in old.keys() {
        if !new.contains_key(path) {
            changes.push(format!("{path} (removed)"));
        }
    }
    if changes.is_empty() {
        changes.push("schema_command".to_string());
    }
    changes.join(", ")
}

/// Returns `true` if `command` is recorded in the user trust store for `project_root`.
pub fn is_schema_command_trusted(
    project_root: &Path,
    command: &str,
    trust_file_path: Option<&Path>,
) -> Result<bool> {
    Ok(trusted_entry_for(project_root, command, trust_file_path)?.is_some())
}

/// Returns the trust entry for `project_root` even when it is stale.
pub fn trusted_project_entry(
    project_root: &Path,
    trust_file_path: Option<&Path>,
) -> Result<Option<TrustedCommandEntry>> {
    let Some(path) = trust_file_path
        .map(Path::to_path_buf)
        .or_else(default_trust_file_path)
    else {
        return Ok(None);
    };
    let store = read_trust_store(&path)?;
    let root_str = canonical_root_string(project_root);
    Ok(store
        .trusted
        .into_iter()
        .find(|entry| entry.project_root == root_str))
}

/// Describes why a previously trusted project no longer matches its trust record.
pub fn schema_command_trust_mismatch(
    project_root: &Path,
    command: &str,
    trust_file_path: Option<&Path>,
) -> Result<Option<String>> {
    let Some(entry) = trusted_project_entry(project_root, trust_file_path)? else {
        return Ok(None);
    };
    let current = collect_schema_command_inputs(project_root, command)?;
    if entry.sha256 == trust_digest(command, &current) {
        return Ok(None);
    }
    Ok(Some(describe_trust_mismatch_from_inputs(&current, &entry)))
}

fn committed_uri_target(raw_uri: &str) -> String {
    let trimmed = raw_uri.trim();
    if let Ok(parsed) = url::Url::parse(trimmed) {
        let scheme = parsed.scheme().to_ascii_lowercase();
        if let Some(host) = parsed.host_str() {
            let host = host.to_ascii_lowercase();
            return match parsed.port() {
                Some(port) => format!("{scheme}://{host}:{port}"),
                None => format!("{scheme}://{host}"),
            };
        }
        return format!("{scheme}:{}", parsed.path());
    }
    format!("raw:{}", sha256_prefixed(trimmed.as_bytes()))
}

/// Records `command` and URI-bound `password_env` approvals for `project_root`.
///
/// Stores the digest of the raw command and its project-local inputs alongside a redacted
/// display string so inline credentials are never persisted to `trusted.toml`.
pub fn trust_project_with_bindings(
    project_root: &Path,
    command: Option<&str>,
    env_bindings: &[TrustedEnvBinding],
    trust_file_path: Option<&Path>,
) -> Result<PathBuf> {
    let path = trust_file_path
        .map(Path::to_path_buf)
        .or_else(default_trust_file_path)
        .ok_or_else(|| {
            Error::ConfigError("Cannot determine trust store path (HOME is unset)".to_string())
        })?;
    let mut store = read_trust_store(&path)?;
    let root_str = canonical_root_string(project_root);
    let command = command.unwrap_or("");
    let inputs = collect_schema_command_inputs(project_root, command)?;
    let digest = trust_digest(command, &inputs);
    store.trusted.retain(|entry| entry.project_root != root_str);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let mut bindings: Vec<TrustedEnvBinding> = env_bindings.to_vec();
    bindings.sort_by(|a, b| {
        a.profile
            .cmp(&b.profile)
            .then_with(|| a.password_env.cmp(&b.password_env))
            .then_with(|| a.uri_target.cmp(&b.uri_target))
    });
    bindings.dedup();
    let mut allowed_env: Vec<String> = bindings.iter().map(|b| b.password_env.clone()).collect();
    allowed_env.sort();
    allowed_env.dedup();
    store.trusted.push(TrustedCommandEntry {
        project_root: root_str,
        command: redact_command(command),
        sha256: digest,
        inputs,
        allowed_env,
        env_bindings: bindings,
        trusted_at_ms: now_ms,
    });
    write_trust_store(&path, &store)?;
    Ok(path)
}

/// Records `command` and the optional committed `password_env` names for `project_root`.
///
/// Resolves each allowed variable name to its profile URI target from the project configuration
/// so changing a committed URI later invalidates the approval.
pub fn trust_project(
    project_root: &Path,
    command: Option<&str>,
    allowed_env: &[String],
    trust_file_path: Option<&Path>,
) -> Result<PathBuf> {
    let bindings = if allowed_env.is_empty() {
        Vec::new()
    } else {
        let resolved = load_project_config(&ConfigLoadOptions {
            start_dir: Some(project_root.to_path_buf()),
            trust_file_path: trust_file_path.map(Path::to_path_buf),
            allow_untrusted_committed_env: true,
            allow_outside_committed_paths: true,
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })?;
        resolved
            .committed_env_bindings
            .into_iter()
            .filter(|b| allowed_env.iter().any(|name| name == &b.password_env))
            .collect()
    };
    trust_project_with_bindings(project_root, command, &bindings, trust_file_path)
}

/// Records `command` for `project_root` in the user trust store.
pub fn trust_schema_command(
    project_root: &Path,
    command: &str,
    trust_file_path: Option<&Path>,
) -> Result<PathBuf> {
    trust_project(project_root, Some(command), &[], trust_file_path)
}

/// Removes any trust entry for `project_root` from the user trust store.
pub fn revoke_schema_command(project_root: &Path, trust_file_path: Option<&Path>) -> Result<bool> {
    let Some(path) = trust_file_path
        .map(Path::to_path_buf)
        .or_else(default_trust_file_path)
    else {
        return Ok(false);
    };
    if !path.is_file() {
        return Ok(false);
    }
    let mut store = read_trust_store(&path)?;
    let root_str = canonical_root_string(project_root);
    let before = store.trusted.len();
    store.trusted.retain(|entry| entry.project_root != root_str);
    let removed = store.trusted.len() < before;
    if removed {
        write_trust_store(&path, &store)?;
    }
    Ok(removed)
}

/// Lists all entries currently recorded in the user trust store.
pub fn list_trusted_commands(trust_file_path: Option<&Path>) -> Result<Vec<TrustedCommandEntry>> {
    let Some(path) = trust_file_path
        .map(Path::to_path_buf)
        .or_else(default_trust_file_path)
    else {
        return Ok(Vec::new());
    };
    Ok(read_trust_store(&path)?.trusted)
}

fn read_pipe_capped<R: std::io::Read>(mut reader: R, cap: usize) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = reader.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        if buf.len() < cap {
            let take = n.min(cap - buf.len());
            buf.extend_from_slice(&chunk[..take]);
        }
    }
    Ok(buf)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in s.chars().enumerate() {
        if idx >= max_chars {
            out.push_str("... [truncated]");
            break;
        }
        out.push(ch);
    }
    out
}

fn kill_child_process_group(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let pgid = format!("-{}", child.id());
        let _ = Command::new("kill").args(["-KILL", &pgid]).status();
    }
    #[cfg(windows)]
    {
        let pid = child.id().to_string();
        let _ = Command::new("taskkill")
            .args(["/T", "/F", "/PID", &pid])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(any(windows, test))]
fn format_windows_cmd_payload(command: &str) -> String {
    format!("\"{command}\"")
}

type PipeReadRx = std::sync::mpsc::Receiver<std::io::Result<Option<Vec<u8>>>>;

fn recv_pipe_bounded(
    rx: &PipeReadRx,
    other_rx: &PipeReadRx,
    stream_name: &str,
    safe_cmd: &str,
    deadline: std::time::Instant,
    timeout: std::time::Duration,
    child: &mut std::process::Child,
) -> Result<Vec<u8>> {
    let remaining = deadline
        .saturating_duration_since(std::time::Instant::now())
        .max(std::time::Duration::from_millis(50));
    match rx.recv_timeout(remaining) {
        Ok(res) => res
            .map_err(|err| {
                Error::ConfigError(format!(
                    "Failed to read {stream_name} from schema_command '{safe_cmd}': {err}"
                ))
            })
            .map(|opt| opt.unwrap_or_default()),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
            kill_child_process_group(child);
            let _ = rx.recv_timeout(std::time::Duration::from_millis(100));
            let _ = other_rx.recv_timeout(std::time::Duration::from_millis(100));
            Err(Error::ConfigError(format!(
                "schema_command '{safe_cmd}' timed out waiting for {stream_name} EOF after {}s",
                timeout.as_secs()
            )))
        }
        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => Err(Error::ConfigError(format!(
            "Failed to read {stream_name} from schema_command '{safe_cmd}'"
        ))),
    }
}

/// Executes `[project] schema_command` after enforcing the trust boundary.
pub fn execute_schema_command(
    project_root: &Path,
    command: &str,
    trust_flag: bool,
    trust_file_path: Option<&Path>,
) -> Result<String> {
    execute_schema_command_with_timeout(
        project_root,
        command,
        trust_flag,
        trust_file_path,
        std::time::Duration::from_secs(SCHEMA_COMMAND_TIMEOUT_SECS),
    )
}

fn execute_schema_command_with_timeout(
    project_root: &Path,
    command: &str,
    trust_flag: bool,
    trust_file_path: Option<&Path>,
    timeout: std::time::Duration,
) -> Result<String> {
    let safe_cmd = redact_command(command);
    if !trust_flag {
        let inputs = collect_schema_command_inputs(project_root, command)?;
        let digest = trust_digest(command, &inputs);
        let entry = trusted_project_entry(project_root, trust_file_path)?;
        if !entry.as_ref().is_some_and(|e| e.sha256 == digest) {
            let changed = entry
                .as_ref()
                .map(|e| {
                    format!(
                        " Trusted inputs changed since approval: {}.",
                        describe_trust_mismatch_from_inputs(&inputs, e)
                    )
                })
                .unwrap_or_default();
            return Err(Error::UntrustedSchemaCommand(format!(
                "Refusing to execute untrusted [project] schema_command '{safe_cmd}' [{digest}] in '{}';{changed} run `voyager trust` after inspecting the config or pass `--trust-schema-command`",
                project_root.display()
            )));
        }
    }

    #[cfg(windows)]
    let mut cmd_builder = {
        use std::os::windows::process::CommandExt;
        let mut c = Command::new("cmd");
        c.args(["/S", "/C"]);
        c.raw_arg(format_windows_cmd_payload(command));
        c
    };
    #[cfg(not(windows))]
    let mut cmd_builder = {
        let mut c = Command::new("sh");
        c.args(["-c", command]);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            c.process_group(0);
        }
        c
    };
    let mut child = cmd_builder
        .current_dir(project_root)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|err| {
            Error::ConfigError(format!(
                "Failed to spawn schema_command '{safe_cmd}': {err}"
            ))
        })?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let (tx_out, rx_out) = std::sync::mpsc::channel();
    let (tx_err, rx_err) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let res = stdout_pipe
            .map(|p| read_pipe_capped(p, MAX_SCHEMA_COMMAND_OUTPUT_BYTES))
            .transpose();
        let _ = tx_out.send(res);
    });
    std::thread::spawn(move || {
        let res = stderr_pipe
            .map(|p| read_pipe_capped(p, MAX_SCHEMA_COMMAND_OUTPUT_BYTES))
            .transpose();
        let _ = tx_err.send(res);
    });

    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    kill_child_process_group(&mut child);
                    let _ = rx_out.recv_timeout(std::time::Duration::from_millis(100));
                    let _ = rx_err.recv_timeout(std::time::Duration::from_millis(100));
                    return Err(Error::ConfigError(format!(
                        "schema_command '{safe_cmd}' timed out after {}s",
                        timeout.as_secs()
                    )));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(err) => {
                kill_child_process_group(&mut child);
                let _ = rx_out.recv_timeout(std::time::Duration::from_millis(100));
                let _ = rx_err.recv_timeout(std::time::Duration::from_millis(100));
                return Err(Error::ConfigError(format!(
                    "Failed waiting for schema_command '{safe_cmd}': {err}"
                )));
            }
        }
    };

    let stdout_bytes = recv_pipe_bounded(
        &rx_out, &rx_err, "stdout", &safe_cmd, deadline, timeout, &mut child,
    )?;
    let stderr_bytes = recv_pipe_bounded(
        &rx_err, &rx_out, "stderr", &safe_cmd, deadline, timeout, &mut child,
    )?;

    if !status.success() {
        let raw_stderr = String::from_utf8_lossy(&stderr_bytes);
        let safe_stderr = redact_command(&truncate_chars(
            raw_stderr.trim(),
            MAX_SCHEMA_COMMAND_STDERR_CHARS,
        ));
        return Err(Error::ConfigError(format!(
            "schema_command '{safe_cmd}' exited with {status}: {safe_stderr}"
        )));
    }

    String::from_utf8(stdout_bytes).map_err(|err| {
        Error::ConfigError(format!(
            "schema_command '{safe_cmd}' output was not valid UTF-8: {err}"
        ))
    })
}

/// Options for generating initial project configuration via `voyager init`.
#[derive(Debug, Clone)]
pub struct InitProjectOptions {
    /// Target project directory.
    pub dir: PathBuf,
    /// Write `[tool.voyager]` into `pyproject.toml` instead of `voyager.toml`.
    pub pyproject: bool,
    /// Overwrite an existing `voyager.toml` (or `[tool.voyager]` conflict).
    pub force: bool,
    /// Project name (defaults to directory name).
    pub name: Option<String>,
    /// Default dialect (defaults to `"cypher"`).
    pub dialect: String,
    /// Default migrations directory (defaults to `"migrations"`).
    pub migrations_dir: String,
}

impl Default for InitProjectOptions {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("."),
            pyproject: false,
            force: false,
            name: None,
            dialect: "cypher".to_string(),
            migrations_dir: "migrations".to_string(),
        }
    }
}

/// Renders a clean starter `voyager.toml` document with zero plaintext secrets.
pub fn render_voyager_toml_template(name: &str, dialect: &str, migrations_dir: &str) -> String {
    format!(
        "[project]\n\
name = {name:?}\n\
default_profile = \"local\"\n\
\n\
[migrations]\n\
directory = {migrations_dir:?}\n\
# sum_file = \"migrations/voyager.sum\"\n\
# default_target = \"head\"\n\
\n\
[defaults]\n\
dialect = {dialect:?}\n\
limit = {DEFAULT_CONFIG_LIMIT}\n\
optimize = true\n\
optimization_level = \"standard\"\n\
\n\
[ui]\n\
color = true\n\
format = \"text\"\n\
\n\
[codegen]\n\
# output_dir = \"src/generated\"\n\
# language = \"python\"\n\
\n\
[profiles.local]\n\
uri = \"bolt://127.0.0.1:7687\"\n\
username = \"neo4j\"\n\
password_env = \"VOYAGER_PASSWORD\"\n\
dialect = {dialect:?}\n\
read_only = false\n\
protected = false\n\
allow_destructive = false\n"
    )
}

/// Renders a `[tool.voyager]` snippet for `pyproject.toml`.
pub fn render_pyproject_voyager_template(
    name: &str,
    dialect: &str,
    migrations_dir: &str,
) -> String {
    format!(
        "[tool.voyager.project]\n\
name = {name:?}\n\
default_profile = \"local\"\n\
\n\
[tool.voyager.migrations]\n\
directory = {migrations_dir:?}\n\
\n\
[tool.voyager.defaults]\n\
dialect = {dialect:?}\n\
limit = {DEFAULT_CONFIG_LIMIT}\n\
optimize = true\n\
optimization_level = \"standard\"\n\
\n\
[tool.voyager.ui]\n\
color = true\n\
format = \"text\"\n\
\n\
[tool.voyager.codegen]\n\
# output_dir = \"src/generated\"\n\
\n\
[tool.voyager.profiles.local]\n\
uri = \"bolt://127.0.0.1:7687\"\n\
username = \"neo4j\"\n\
password_env = \"VOYAGER_PASSWORD\"\n\
dialect = {dialect:?}\n\
read_only = false\n\
protected = false\n\
allow_destructive = false\n"
    )
}

fn replace_pyproject_voyager_section(existing: &str, snippet: &str) -> Result<String> {
    let mut doc = existing
        .parse::<toml_edit::DocumentMut>()
        .map_err(|err| Error::ConfigError(format!("Invalid existing pyproject.toml: {err}")))?;

    let mut remove_tool = false;
    if let Some(tool_item) = doc.get_mut("tool")
        && let Some(tool_table) = tool_item.as_table_like_mut()
    {
        tool_table.remove("voyager");
        remove_tool = tool_table.is_empty();
    }
    if remove_tool {
        doc.as_table_mut().remove("tool");
    }

    let rendered = doc.to_string();
    let trimmed = rendered.trim_end();
    Ok(if trimmed.is_empty() {
        snippet.to_string()
    } else {
        format!("{trimmed}\n\n{snippet}")
    })
}

/// Writes starter project configuration into `options.dir` and returns the written file path.
pub fn init_project(options: &InitProjectOptions) -> Result<PathBuf> {
    fs::create_dir_all(&options.dir)?;
    let resolved_name = options.name.clone().unwrap_or_else(|| {
        options
            .dir
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.is_empty() && *s != ".")
            .map(str::to_string)
            .unwrap_or_else(|| "voyager-app".to_string())
    });

    if options.pyproject {
        let voyager_toml = options.dir.join(VOYAGER_TOML_FILENAME);
        if voyager_toml.is_file() {
            return Err(Error::ConfigError(format!(
                "'{}' already exists; remove it before configuring [tool.voyager] in {}",
                voyager_toml.display(),
                PYPROJECT_TOML_FILENAME
            )));
        }

        let target = options.dir.join(PYPROJECT_TOML_FILENAME);
        let snippet = render_pyproject_voyager_template(
            &resolved_name,
            &options.dialect,
            &options.migrations_dir,
        );
        if target.exists() {
            let existing = fs::read_to_string(&target)?;
            let doc: toml::Value = toml::from_str(&existing).map_err(|err| {
                Error::ConfigError(format!(
                    "Invalid existing '{}': {}",
                    target.display(),
                    format_toml_error(&err, Some(&existing))
                ))
            })?;
            let has_voyager = doc.get("tool").and_then(|t| t.get("voyager")).is_some();
            if has_voyager && !options.force {
                return Err(Error::ConfigError(format!(
                    "'{}' already contains [tool.voyager] (pass --force to overwrite)",
                    target.display()
                )));
            }
            let updated = if has_voyager {
                replace_pyproject_voyager_section(&existing, &snippet)?
            } else {
                let sep = if existing.ends_with('\n') {
                    "\n"
                } else {
                    "\n\n"
                };
                format!("{existing}{sep}{snippet}")
            };
            write_file_atomic(&target, updated.as_bytes(), None)?;
        } else {
            let header = format!(
                "[project]\nname = {:?}\nversion = \"0.1.0\"\n\n{snippet}",
                resolved_name
            );
            write_file_atomic(&target, header.as_bytes(), None)?;
        }
        return Ok(target);
    }

    let pyproject = options.dir.join(PYPROJECT_TOML_FILENAME);
    if pyproject.is_file() && parse_pyproject_voyager(&pyproject)?.is_some() {
        return Err(Error::ConfigError(format!(
            "'{}' already contains [tool.voyager]; refusing to create conflicting {}",
            pyproject.display(),
            VOYAGER_TOML_FILENAME
        )));
    }
    let target = options.dir.join(VOYAGER_TOML_FILENAME);
    if target.exists() && !options.force {
        return Err(Error::ConfigError(format!(
            "'{}' already exists (pass --force to overwrite)",
            target.display()
        )));
    }

    let body =
        render_voyager_toml_template(&resolved_name, &options.dialect, &options.migrations_dir);
    write_file_atomic(&target, body.as_bytes(), None)?;
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ErrorCode;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn tempdir() -> std::io::Result<TempDir> {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = env::temp_dir().join(format!("voyager-cfg-test-{}-{id}", std::process::id()));
        fs::create_dir_all(&dir)?;
        Ok(TempDir(dir))
    }

    #[test]
    fn defaults_and_precedence_layers_merge_in_order() {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        let sub = repo.join("services/api");
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        fs::create_dir_all(&sub).expect("sub");
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .status
                .success()
        );

        // User config (lowest file layer)
        let user_cfg = tmp.path().join("user_config.toml");
        fs::write(
            &user_cfg,
            r#"
[defaults]
dialect = "age"
limit = 250
optimize = false

[ui]
color = true
format = "text"

[profiles.dev]
uri = "bolt://user-host:7687"
username = "user_name"
read_only = false
protected = true
"#,
        )
        .expect("write user cfg");

        // Project config (voyager.toml) overrides user config
        fs::write(
            repo.join("voyager.toml"),
            r#"
[project]
name = "demo"
default_profile = "dev"

[migrations]
directory = "db/migrations"
sum_file = "db/custom.sum"
default_target = "0002_init"

[defaults]
dialect = "falkordb"
limit = 50

[profiles.dev]
uri = "falkordb://proj-host:6379/proj_graph"
protected = true
allow_destructive = false

[profiles.prod]
uri = "neo4j://prod-host:7687"
read_only = true
protected = true
"#,
        )
        .expect("write voyager.toml");

        // Local override (.voyager.local.toml) overrides voyager.toml
        fs::write(
            repo.join(".voyager.local.toml"),
            r#"
[defaults]
limit = 25

[profiles.dev]
uri = "bolt://local-user:localpass@127.0.0.1:7687"
password = "local_secret_password"
allow_destructive = true
"#,
        )
        .expect("write local");

        let trust_path = tmp.path().join("trusted.toml");

        // 1) File layers only (no env, no CLI)
        let resolved_files = load_project_config(&ConfigLoadOptions {
            start_dir: Some(sub.clone()),
            user_config_path: Some(user_cfg.clone()),
            trust_file_path: Some(trust_path.clone()),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("load file layers");

        assert_eq!(resolved_files.project_root.as_deref(), Some(repo.as_path()));
        assert_eq!(resolved_files.active_profile.as_deref(), Some("dev"));
        assert_eq!(resolved_files.defaults.limit, 25);
        assert_eq!(resolved_files.defaults.dialect, "falkordb");
        assert!(!resolved_files.defaults.optimize);
        assert_eq!(
            resolved_files.migrations.directory,
            repo.join("db/migrations")
        );
        assert_eq!(
            resolved_files.migrations.sum_file,
            Some(repo.join("db/custom.sum"))
        );
        assert_eq!(
            resolved_files.migrations.default_target.as_deref(),
            Some("0002_init")
        );
        assert_eq!(
            resolved_files.effective.uri.as_deref(),
            Some("bolt://local-user:localpass@127.0.0.1:7687")
        );
        assert_eq!(
            resolved_files.effective.username.as_deref(),
            Some("user_name")
        );
        assert!(resolved_files.effective.protected);
        // Strictest-wins across file layers: voyager.toml set allow_destructive = false,
        // so .voyager.local.toml setting allow_destructive = true does not override it.
        assert!(!resolved_files.effective.allow_destructive);

        // Redaction masks URI password and plaintext password.
        let redacted = resolved_files.redacted(|u| u.replace("localpass", "***"));
        assert_eq!(redacted.effective.password.as_deref(), Some("***"));
        assert_eq!(
            redacted.effective.uri.as_deref(),
            Some("bolt://local-user:***@127.0.0.1:7687")
        );

        // 2) Env vars select the profile and override non-URI settings. An explicit
        // profile (including VOYAGER_PROFILE) wins over VOYAGER_URI for the URI.
        let mut env_overrides = BTreeMap::new();
        env_overrides.insert("VOYAGER_PROFILE".to_string(), "prod".to_string());
        env_overrides.insert(
            "VOYAGER_URI".to_string(),
            "neo4j://env-host:7687".to_string(),
        );
        env_overrides.insert("VOYAGER_DIALECT".to_string(), "sql_pgq".to_string());
        env_overrides.insert("VOYAGER_OPTIMIZE".to_string(), "aggressive".to_string());
        env_overrides.insert("NO_COLOR".to_string(), "1".to_string());

        let resolved_env = load_project_config(&ConfigLoadOptions {
            start_dir: Some(sub.clone()),
            user_config_path: Some(user_cfg.clone()),
            trust_file_path: Some(trust_path.clone()),
            env_overrides: env_overrides.clone(),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("load env layer");

        assert_eq!(resolved_env.active_profile.as_deref(), Some("prod"));
        assert_eq!(
            resolved_env.effective.uri.as_deref(),
            Some("neo4j://prod-host:7687")
        );
        assert_eq!(resolved_env.effective.dialect, "sql_pgq");
        assert!(resolved_env.effective.optimize);
        assert_eq!(resolved_env.effective.optimization_level, "aggressive");
        assert!(!resolved_env.effective.color);
        assert!(resolved_env.effective.read_only);

        // Without an explicit profile selector, VOYAGER_URI still wins over the
        // project's profiles.
        let mut uri_only = env_overrides.clone();
        uri_only.remove("VOYAGER_PROFILE");
        let resolved_uri_only = load_project_config(&ConfigLoadOptions {
            start_dir: Some(sub.clone()),
            user_config_path: Some(user_cfg.clone()),
            trust_file_path: Some(trust_path.clone()),
            env_overrides: uri_only,
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("load env URI layer");
        assert_eq!(
            resolved_uri_only.effective.uri.as_deref(),
            Some("neo4j://env-host:7687")
        );

        // 3) CLI overrides win over env vars
        let resolved_cli = load_project_config(&ConfigLoadOptions {
            start_dir: Some(sub),
            user_config_path: Some(user_cfg),
            trust_file_path: Some(trust_path),
            env_overrides,
            profile: Some("dev".to_string()),
            uri: Some("bolt://cli-host:7687".to_string()),
            dialect: Some("cypher".to_string()),
            optimize: Some(false),
            read_only: Some(true),
            protected: Some(false),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("load cli layer");

        assert_eq!(resolved_cli.active_profile.as_deref(), Some("dev"));
        assert_eq!(
            resolved_cli.effective.uri.as_deref(),
            Some("bolt://cli-host:7687")
        );
        assert_eq!(resolved_cli.effective.dialect, "cypher");
        assert!(!resolved_cli.effective.optimize);
        assert_eq!(resolved_cli.effective.optimization_level, "none");
        assert!(resolved_cli.effective.read_only);
        assert!(!resolved_cli.effective.protected);
    }

    #[test]
    fn defaults_dialect_explicit_tracks_set_defaults_layers() {
        let tmp = tempdir().expect("tempdir");
        let project = tmp.path().join("project");
        fs::create_dir_all(&project).expect("project dir");
        let user_config = tmp.path().join("user.toml");
        let missing_user = tmp.path().join("missing-user.toml");
        let trust_path = tmp.path().join("trusted.toml");

        let load = |user: &Path, env_overrides: BTreeMap<String, String>| {
            load_project_config(&ConfigLoadOptions {
                start_dir: Some(project.clone()),
                user_config_path: Some(user.to_path_buf()),
                trust_file_path: Some(trust_path.clone()),
                env_overrides,
                ignore_process_env: true,
                ..ConfigLoadOptions::default()
            })
            .expect("load config")
        };

        let no_config = load(&missing_user, BTreeMap::new());
        assert!(!no_config.defaults_dialect_explicit);
        assert_eq!(no_config.defaults.dialect, "cypher");

        // A profile dialect is not a `[defaults]` dialect.
        fs::write(
            project.join("voyager.toml"),
            "[profiles.dev]\ndialect = \"age\"\n",
        )
        .expect("write profile dialect");
        let profile_only = load(&missing_user, BTreeMap::new());
        assert!(!profile_only.defaults_dialect_explicit);

        fs::write(
            project.join("voyager.toml"),
            "[defaults]\ndialect = \"cypher\"\n",
        )
        .expect("write project defaults");
        let project_explicit = load(&missing_user, BTreeMap::new());
        assert!(project_explicit.defaults_dialect_explicit);
        assert_eq!(project_explicit.defaults.dialect, "cypher");

        fs::remove_file(project.join("voyager.toml")).expect("remove project config");
        fs::write(&user_config, "[defaults]\ndialect = \"age\"\n").expect("write user config");
        let user_explicit = load(&user_config, BTreeMap::new());
        assert!(user_explicit.defaults_dialect_explicit);
        assert_eq!(user_explicit.defaults.dialect, "age");

        fs::remove_file(&user_config).expect("remove user config");
        let mut env_overrides = BTreeMap::new();
        env_overrides.insert("VOYAGER_DIALECT".to_string(), "duck_pgq".to_string());
        let env_explicit = load(&missing_user, env_overrides);
        assert!(env_explicit.defaults_dialect_explicit);
        assert_eq!(env_explicit.defaults.dialect, "duck_pgq");
    }

    #[test]
    fn pyproject_fallback_conflict_and_git_root_boundary() {
        let tmp = tempdir().expect("tempdir");
        let outer = tmp.path();
        // Outer voyager.toml must NOT be loaded across a .git boundary.
        fs::write(
            outer.join("voyager.toml"),
            "[defaults]\ndialect = \"age\"\n",
        )
        .expect("outer voyager.toml");

        let repo = outer.join("repo");
        let nested = repo.join("pkg");
        fs::create_dir_all(repo.join(".git")).expect(".git");
        fs::create_dir_all(&nested).expect("nested");

        // pyproject.toml without [tool.voyager] is ignored, and .git stops upward discovery.
        fs::write(
            repo.join("pyproject.toml"),
            "[project]\nname = \"py-only\"\n",
        )
        .expect("pyproject without voyager");

        let no_cfg = load_project_config(&ConfigLoadOptions {
            start_dir: Some(nested.clone()),
            user_config_path: Some(tmp.path().join("missing-user.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("no config inside repo");
        assert_eq!(no_cfg.project_root, None);
        assert_eq!(no_cfg.defaults.dialect, "cypher");
        assert_eq!(no_cfg.defaults.limit, 100);

        // Adding [tool.voyager] in pyproject.toml works as fallback.
        fs::write(
            repo.join("pyproject.toml"),
            "[project]\nname = \"py\"\n\n[tool.voyager.defaults]\ndialect = \"iso_gql\"\nlimit = 42\n",
        )
        .expect("pyproject with tool.voyager");

        let py_cfg = load_project_config(&ConfigLoadOptions {
            start_dir: Some(nested.clone()),
            user_config_path: Some(tmp.path().join("missing-user.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("pyproject fallback");
        assert_eq!(py_cfg.defaults.dialect, "iso_gql");
        assert_eq!(py_cfg.defaults.limit, 42);
        assert_eq!(
            py_cfg.sources.project_config.as_deref(),
            Some(repo.join("pyproject.toml").as_path())
        );

        // Both voyager.toml and pyproject.toml [tool.voyager] in the same directory conflict.
        fs::write(
            repo.join("voyager.toml"),
            "[defaults]\ndialect = \"cypher\"\n",
        )
        .expect("conflicting voyager.toml");
        let conflict = load_project_config(&ConfigLoadOptions {
            start_dir: Some(nested),
            user_config_path: Some(tmp.path().join("missing-user.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect_err("both files conflict");
        assert_eq!(conflict.code(), ErrorCode::ConfigError);
    }

    #[test]
    fn plaintext_password_in_voyager_toml_is_rejected() {
        let tmp = tempdir().expect("tempdir");
        fs::write(
            tmp.path().join("voyager.toml"),
            "[profiles.prod]\nuri = \"bolt://localhost:7687\"\nusername = \"neo4j\"\npassword = \"hunter2\"\n",
        )
        .expect("write voyager.toml");

        let err = load_project_config(&ConfigLoadOptions {
            start_dir: Some(tmp.path().to_path_buf()),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect_err("plaintext password must be rejected");
        assert_eq!(err.code(), ErrorCode::ConfigError);
        assert!(err.to_string().contains("Plaintext 'password'"));
    }

    #[test]
    fn env_file_strips_unquoted_inline_comments_and_keeps_quoted_hashes() {
        let tmp = tempdir().expect("tempdir");
        let env_path = tmp.path().join(".env");
        fs::write(
            &env_path,
            "PLAIN=value # comment\nHASH=abc#def\nDOUBLE=\"value # kept\"\nSINGLE='value # kept'\nTRAILING=\"value\" # comment\n",
        )
        .expect("write .env");

        let vars = parse_env_file(&env_path).expect("parse env file");
        assert_eq!(vars.get("PLAIN").map(String::as_str), Some("value"));
        assert_eq!(vars.get("HASH").map(String::as_str), Some("abc#def"));
        assert_eq!(vars.get("DOUBLE").map(String::as_str), Some("value # kept"));
        assert_eq!(vars.get("SINGLE").map(String::as_str), Some("value # kept"));
        assert_eq!(vars.get("TRAILING").map(String::as_str), Some("value"));
    }

    #[test]
    fn env_file_keeps_escaped_quotes_hash_only_values_and_trims_trailing_spaces() {
        let tmp = tempdir().expect("tempdir");
        let env_path = tmp.path().join(".env");
        fs::write(
            &env_path,
            "ESCAPED=\"va\\\"lue\"\nHASH_ONLY=#value\nTRAILING_SPACES=value   \n",
        )
        .expect("write .env");

        let vars = parse_env_file(&env_path).expect("parse env file");
        assert_eq!(vars.get("ESCAPED").map(String::as_str), Some("va\"lue"));
        assert_eq!(vars.get("HASH_ONLY").map(String::as_str), Some("#value"));
        assert_eq!(
            vars.get("TRAILING_SPACES").map(String::as_str),
            Some("value")
        );
    }

    #[test]
    fn invalid_defaults_optimization_level_is_a_config_error() {
        let tmp = tempdir().expect("tempdir");
        fs::write(
            tmp.path().join("voyager.toml"),
            "[defaults]\noptimization_level = \"bogus\"\n",
        )
        .expect("write voyager.toml");

        let err = load_project_config(&ConfigLoadOptions {
            start_dir: Some(tmp.path().to_path_buf()),
            user_config_path: Some(tmp.path().join("missing-user.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect_err("an unknown optimization_level must fail configuration resolution");
        assert_eq!(err.code(), ErrorCode::ConfigError);
        assert!(
            err.to_string()
                .contains("Invalid [defaults] optimization_level 'bogus'"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn atomic_write_refuses_a_read_only_target_and_keeps_it_intact() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().expect("tempdir");
        let path = tmp.path().join("voyager.toml");
        fs::write(&path, "original\n").expect("write original");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).expect("chmod read-only");

        let error = write_file_atomic(&path, b"replacement\n", None)
            .expect_err("read-only target must be refused");
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        assert_eq!(
            fs::read_to_string(&path).expect("read original"),
            "original\n"
        );
        assert!(
            fs::read_dir(tmp.path())
                .expect("list tempdir")
                .all(|entry| !entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .contains("voyager-tmp-")),
            "temporary file left behind"
        );

        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).expect("restore mode");
    }

    #[test]
    fn env_file_is_opt_in_only() {
        let tmp = tempdir().expect("tempdir");
        let env_path = tmp.path().join(".env");
        fs::write(
            &env_path,
            "VOYAGER_PROFILE=staging\n# comment\nexport VOYAGER_STAGING_PASSWORD='s3cr3t'\n",
        )
        .expect("write .env");
        fs::write(
            tmp.path().join("voyager.toml"),
            "[profiles.staging]\nuri = \"bolt://localhost:7687\"\nusername = \"neo4j\"\npassword_env = \"VOYAGER_STAGING_PASSWORD\"\n",
        )
        .expect("write voyager.toml");

        // Without env_file, .env is ignored.
        let without_env = load_project_config(&ConfigLoadOptions {
            start_dir: Some(tmp.path().to_path_buf()),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("load without env file");
        assert_eq!(without_env.active_profile, None);

        // With env_file, VOYAGER_PROFILE and STAGING_PASS are resolved.
        let with_env = load_project_config(&ConfigLoadOptions {
            start_dir: Some(tmp.path().to_path_buf()),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            env_file: Some(env_path),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("load with env file");
        assert_eq!(with_env.active_profile.as_deref(), Some("staging"));
        assert_eq!(
            with_env
                .resolve_effective_password(None)
                .expect("resolve password")
                .as_deref(),
            Some("s3cr3t")
        );
    }

    #[test]
    fn schema_command_trust_boundary_blocks_until_trusted_or_flagged() {
        let tmp = tempdir().expect("tempdir");
        let trust_path = tmp.path().join("trusted.toml");
        #[cfg(windows)]
        let cmd = "echo {\"schema_version\":1}";
        #[cfg(not(windows))]
        let cmd = "printf '{\"schema_version\":1}'";

        // Untrusted without flag -> UntrustedSchemaCommand
        let err = execute_schema_command(tmp.path(), cmd, false, Some(&trust_path))
            .expect_err("untrusted schema_command must fail");
        assert_eq!(err.code(), ErrorCode::UntrustedSchemaCommand);

        // Explicit one-shot --trust-schema-command flag succeeds without persisting trust.
        let out_flag = execute_schema_command(tmp.path(), cmd, true, Some(&trust_path))
            .expect("one-shot trust flag");
        assert_eq!(out_flag.trim(), "{\"schema_version\":1}");
        assert!(!is_schema_command_trusted(tmp.path(), cmd, Some(&trust_path)).expect("check"));

        // Persisting trust allows execution without flag.
        trust_schema_command(tmp.path(), cmd, Some(&trust_path)).expect("trust");
        assert!(is_schema_command_trusted(tmp.path(), cmd, Some(&trust_path)).expect("check"));
        let out_trusted = execute_schema_command(tmp.path(), cmd, false, Some(&trust_path))
            .expect("persisted trust");
        assert_eq!(out_trusted.trim(), "{\"schema_version\":1}");

        // Changing the command invalidates prior trust.
        let changed = execute_schema_command(tmp.path(), "echo evil", false, Some(&trust_path))
            .expect_err("modified command must not be trusted");
        assert_eq!(changed.code(), ErrorCode::UntrustedSchemaCommand);

        // Revoking removes trust.
        assert!(revoke_schema_command(tmp.path(), Some(&trust_path)).expect("revoke"));
        let revoked = execute_schema_command(tmp.path(), cmd, false, Some(&trust_path))
            .expect_err("revoked command must fail");
        assert_eq!(revoked.code(), ErrorCode::UntrustedSchemaCommand);
    }

    #[test]
    fn toml_parse_errors_never_leak_source_lines() {
        let tmp = tempdir().expect("tempdir");
        fs::write(
            tmp.path().join("voyager.toml"),
            "[profiles.prod]\nuri = \"bolt://localhost:7687\"\npassword = \"hunter2-unclosed\n",
        )
        .expect("write malformed toml");

        let err = load_project_config(&ConfigLoadOptions {
            start_dir: Some(tmp.path().to_path_buf()),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect_err("malformed toml must fail");
        assert_eq!(err.code(), ErrorCode::ConfigError);
        let msg = err.to_string();
        assert!(!msg.contains("hunter2-unclosed"), "leaked secret: {msg}");
        assert!(msg.contains("line 3"), "{msg}");

        let py_dir = tmp.path().join("py");
        fs::create_dir_all(&py_dir).unwrap();
        fs::write(
            py_dir.join("pyproject.toml"),
            "[tool.voyager.profiles.prod]\npassword = \"hunter2-py-unclosed\n",
        )
        .unwrap();
        let py_err = load_project_config(&ConfigLoadOptions {
            start_dir: Some(py_dir),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect_err("malformed pyproject must fail");
        assert!(!py_err.to_string().contains("hunter2-py-unclosed"));
    }

    #[test]
    fn embedded_uri_credentials_rejected_in_committed_configs_and_min_ttl_enforced() {
        let tmp = tempdir().expect("tempdir");
        for uri in [
            "bolt://user:hunter2@host:7687",
            "bolt://user:p/ss@host:7687",
            "bolt://user:p?ss@host:7687",
            "bolt://user:p#ss@host:7687",
            "falkordb://host:6379?token=tok_secret",
        ] {
            let dir = tmp.path().join("case");
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("voyager.toml"),
                format!("[profiles.dev]\nuri = {uri:?}\n"),
            )
            .unwrap();
            let err = load_project_config(&ConfigLoadOptions {
                start_dir: Some(dir.clone()),
                user_config_path: Some(tmp.path().join("missing.toml")),
                trust_file_path: Some(tmp.path().join("trusted.toml")),
                ignore_process_env: true,
                ..ConfigLoadOptions::default()
            })
            .expect_err("embedded URI credential in voyager.toml must be rejected");
            assert_eq!(err.code(), ErrorCode::ConfigError, "{uri}: {err}");
            assert!(!err.to_string().contains("hunter2"), "{err}");
            fs::remove_dir_all(&dir).unwrap();
        }

        // Legitimate `@` in path or query without userinfo MUST be allowed and uncorrupted (F4).
        for ok_uri in [
            "bolt://localhost:7687/db?contact=ops@example.com",
            "bolt://localhost:7687/db/team@prod",
            "bolt://neo4j@localhost:7687/db?contact=ops@example.com",
        ] {
            let ok_dir = tmp.path().join("ok_at");
            fs::create_dir_all(&ok_dir).unwrap();
            fs::write(
                ok_dir.join("voyager.toml"),
                format!("[project]\ndefault_profile = \"dev\"\n[profiles.dev]\nuri = {ok_uri:?}\n"),
            )
            .unwrap();
            let loaded = load_project_config(&ConfigLoadOptions {
                start_dir: Some(ok_dir.clone()),
                user_config_path: Some(tmp.path().join("missing.toml")),
                trust_file_path: Some(tmp.path().join("trusted.toml")),
                ignore_process_env: true,
                ..ConfigLoadOptions::default()
            })
            .expect("legitimate @ in path/query must be allowed");
            assert_eq!(loaded.effective.uri.as_deref(), Some(ok_uri));
            assert_eq!(redact_uri_inline(ok_uri), ok_uri);
            fs::remove_dir_all(&ok_dir).unwrap();
        }

        let ttl_dir = tmp.path().join("ttl");
        fs::create_dir_all(&ttl_dir).unwrap();
        fs::write(
            ttl_dir.join("voyager.toml"),
            "[migrations]\nlock_ttl_seconds = 0\n",
        )
        .unwrap();
        let ttl_err = load_project_config(&ConfigLoadOptions {
            start_dir: Some(ttl_dir),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect_err("lock_ttl_seconds = 0 must be rejected");
        assert_eq!(ttl_err.code(), ErrorCode::ConfigError);
    }

    #[test]
    fn tracked_local_config_emits_warning() {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("gitrepo");
        fs::create_dir_all(&repo).unwrap();
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        assert!(
            Command::new("git")
                .args(["init"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .status
                .success()
        );
        fs::write(repo.join(".voyager.local.toml"), "[defaults]\nlimit = 42\n").unwrap();
        assert!(
            Command::new("git")
                .args(["add", ".voyager.local.toml"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .status
                .success()
        );
        let cfg = load_project_config(&ConfigLoadOptions {
            start_dir: Some(repo.clone()),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("load config");
        assert!(
            cfg.warnings.iter().any(|w| w.contains("tracked by git")),
            "{:?}",
            cfg.warnings
        );

        // Tracked `.voyager.local.toml` with plaintext password is treated as committed and rejected.
        fs::write(
            repo.join(".voyager.local.toml"),
            "[profiles.dev]\npassword = \"local_pw\"\n",
        )
        .unwrap();
        let err = load_project_config(&ConfigLoadOptions {
            start_dir: Some(repo),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect_err("tracked local config with plaintext password must fail");
        assert_eq!(err.code(), ErrorCode::ConfigError);
    }

    #[test]
    fn init_pyproject_force_preserves_other_sections_and_prevents_conflicts() {
        let tmp = tempdir().expect("tempdir");
        let py_dir = tmp.path().join("py");
        fs::create_dir_all(&py_dir).unwrap();
        fs::write(
            py_dir.join("pyproject.toml"),
            "[build-system]\nrequires = [\"hatchling\"]\n\n\
             [project]\nname = \"my-real-pkg\"\nversion = \"1.2.3\"\n\n\
             # comment above voyager\n\
             [tool.voyager.defaults]\ndialect = \"age\"\n\n\
             [tool.voyager.profiles.old]\nuri = \"bolt://old:7687\"\n\n\
             # comment above ruff\n\
             [tool.ruff]\nline-length = 100 # keep inline\n",
        )
        .unwrap();

        init_project(&InitProjectOptions {
            dir: py_dir.clone(),
            pyproject: true,
            force: true,
            name: Some("my-real-pkg".to_string()),
            dialect: "falkordb".to_string(),
            migrations_dir: "db/mig".to_string(),
        })
        .expect("init --pyproject --force");

        let updated = fs::read_to_string(py_dir.join("pyproject.toml")).unwrap();
        assert!(updated.contains("[build-system]"), "{updated}");
        assert!(updated.contains("name = \"my-real-pkg\""), "{updated}");
        assert!(updated.contains("version = \"1.2.3\""), "{updated}");
        assert!(updated.contains("# comment above ruff"), "{updated}");
        assert!(updated.contains("[tool.ruff]"), "{updated}");
        assert!(
            updated.contains("line-length = 100 # keep inline"),
            "{updated}"
        );
        assert!(
            !updated.contains("[tool.voyager.profiles.old]"),
            "{updated}"
        );
        assert!(updated.contains("dialect = \"falkordb\""), "{updated}");

        // Refuses creating voyager.toml alongside existing [tool.voyager] even with --force.
        let conflict_a = init_project(&InitProjectOptions {
            dir: py_dir.clone(),
            pyproject: false,
            force: true,
            ..InitProjectOptions::default()
        })
        .expect_err("must not create conflicting voyager.toml");
        assert_eq!(conflict_a.code(), ErrorCode::ConfigError);

        // Symmetrically refuses --pyproject when voyager.toml exists, even with --force.
        let v_dir = tmp.path().join("voy");
        init_project(&InitProjectOptions {
            dir: v_dir.clone(),
            ..InitProjectOptions::default()
        })
        .unwrap();
        let conflict_b = init_project(&InitProjectOptions {
            dir: v_dir,
            pyproject: true,
            force: true,
            ..InitProjectOptions::default()
        })
        .expect_err("must not create conflicting [tool.voyager]");
        assert_eq!(conflict_b.code(), ErrorCode::ConfigError);

        // Inline `[tool]\nvoyager = { ... }` form preserves comments and unrelated sections (F12).
        let inline_dir = tmp.path().join("inline_py");
        fs::create_dir_all(&inline_dir).unwrap();
        fs::write(
            inline_dir.join("pyproject.toml"),
            "# Top project comment\n\
             [project]\n\
             name = \"inline-app\"\n\n\
             [tool]\n\
             voyager = { defaults = { dialect = \"age\" } }\n\n\
             # Keep ruff comment\n\
             [tool.ruff]\n\
             line-length = 100 # inline comment\n",
        )
        .unwrap();
        init_project(&InitProjectOptions {
            dir: inline_dir.clone(),
            pyproject: true,
            force: true,
            name: Some("inline-app".to_string()),
            dialect: "falkordb".to_string(),
            migrations_dir: "migrations".to_string(),
        })
        .expect("init --pyproject --force inline form");
        let inline_updated = fs::read_to_string(inline_dir.join("pyproject.toml")).unwrap();
        assert!(
            inline_updated.contains("# Top project comment"),
            "{inline_updated}"
        );
        assert!(
            inline_updated.contains("# Keep ruff comment"),
            "{inline_updated}"
        );
        assert!(
            inline_updated.contains("# inline comment"),
            "{inline_updated}"
        );
        assert!(!inline_updated.contains("voyager = {"), "{inline_updated}");
        assert!(
            inline_updated.contains("dialect = \"falkordb\""),
            "{inline_updated}"
        );
    }

    #[test]
    fn schema_command_redacts_secrets_and_trust_store_uses_0600() {
        let tmp = tempdir().expect("tempdir");
        let trust_path = tmp.path().join("trusted.toml");
        #[cfg(unix)]
        let (secret_cmd, other_cmd) = (
            "API_TOKEN=super_tok_999 sh -c 'echo err >&2; exit 1' --password=pw_999",
            "API_TOKEN=other sh -c 'echo err >&2; exit 1' --password=pw_999",
        );
        #[cfg(not(unix))]
        let (secret_cmd, other_cmd) = (
            "echo err --token=super_tok_999 --password=pw_999 1>&2 && exit 1",
            "echo err --token=other --password=pw_999 1>&2 && exit 1",
        );

        let untrusted = execute_schema_command(tmp.path(), secret_cmd, false, Some(&trust_path))
            .expect_err("untrusted");
        assert!(!untrusted.to_string().contains("super_tok_999"));
        assert!(!untrusted.to_string().contains("pw_999"));

        trust_schema_command(tmp.path(), secret_cmd, Some(&trust_path)).expect("trust");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&trust_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "trust store mode must be 0600, got {mode:o}");
        }
        // Trust store persists only digest + redacted display string, never raw secrets (F15).
        let trust_contents = fs::read_to_string(&trust_path).unwrap();
        assert!(
            !trust_contents.contains("super_tok_999"),
            "{trust_contents}"
        );
        assert!(!trust_contents.contains("pw_999"), "{trust_contents}");
        assert!(
            is_schema_command_trusted(tmp.path(), secret_cmd, Some(&trust_path)).unwrap(),
            "raw command still matches stored sha256 digest"
        );
        assert!(!is_schema_command_trusted(tmp.path(), other_cmd, Some(&trust_path)).unwrap());

        let failed = execute_schema_command(tmp.path(), secret_cmd, false, Some(&trust_path))
            .expect_err("nonzero exit");
        assert!(!failed.to_string().contains("super_tok_999"));
        assert!(!failed.to_string().contains("pw_999"));

        // Timeout with sleeping grandchild returns quickly without hanging on open pipes (F17).
        #[cfg(unix)]
        {
            let started = std::time::Instant::now();
            let timed_out = execute_schema_command_with_timeout(
                tmp.path(),
                "sleep 30 & wait",
                true,
                Some(&trust_path),
                std::time::Duration::from_millis(150),
            )
            .expect_err("sleeping command must time out");
            assert!(timed_out.to_string().contains("timed out"), "{timed_out}");
            assert!(
                started.elapsed() < std::time::Duration::from_secs(3),
                "timeout hung for {:?}",
                started.elapsed()
            );

            // Success-path shell exit with a grandchild still holding stdout open must also time out
            // and kill the process group instead of hanging on EOF (N9).
            let started_eof = std::time::Instant::now();
            let eof_timed_out = execute_schema_command_with_timeout(
                tmp.path(),
                "sleep 30 & echo '{\"ok\":true}'",
                true,
                Some(&trust_path),
                std::time::Duration::from_millis(150),
            )
            .expect_err("leaked grandchild holding stdout must time out");
            assert!(
                eof_timed_out.to_string().contains("timed out"),
                "{eof_timed_out}"
            );
            assert!(
                started_eof.elapsed() < std::time::Duration::from_secs(3),
                "success-path pipe read hung for {:?}",
                started_eof.elapsed()
            );
        }

        #[cfg(windows)]
        {
            let marker = tmp.path().join("win_ping_marker.txt");
            let win_cmd = format!("ping -n 30 127.0.0.1 > \"{}\"", marker.display());
            let started = std::time::Instant::now();
            let timed_out = execute_schema_command_with_timeout(
                tmp.path(),
                &win_cmd,
                true,
                Some(&trust_path),
                std::time::Duration::from_millis(150),
            )
            .expect_err("sleeping Windows command must time out");
            assert!(timed_out.to_string().contains("timed out"), "{timed_out}");
            assert!(
                started.elapsed() < std::time::Duration::from_secs(3),
                "Windows timeout hung for {:?}",
                started.elapsed()
            );
            assert!(
                marker.exists(),
                "expected cmd.exe / ping.exe to create marker file before timeout"
            );
            // On Windows, `remove_file` fails with a sharing violation while any child (`ping.exe`)
            // still holds an open handle to `marker`, proving taskkill /T reaped the process tree.
            let mut removed = false;
            for _ in 0..20 {
                if fs::remove_file(&marker).is_ok() {
                    removed = true;
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            assert!(
                removed,
                "descendant ping.exe still holds open handle to '{}' after timeout",
                marker.display()
            );
        }

        assert_eq!(
            format_windows_cmd_payload("type \"C:\\Program Files\\schema.json\""),
            "\"type \"C:\\Program Files\\schema.json\"\""
        );
    }

    #[cfg(unix)]
    #[test]
    fn trust_store_rewrite_forces_0600_over_a_wider_existing_mode() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempdir().expect("tempdir");
        let trust_path = tmp.path().join("trusted.toml");
        fs::write(&trust_path, "").expect("write existing trust store");
        fs::set_permissions(&trust_path, fs::Permissions::from_mode(0o644)).expect("chmod 0644");

        trust_schema_command(tmp.path(), "echo ok", Some(&trust_path)).expect("trust");

        let mode = fs::metadata(&trust_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "an existing wider mode must be tightened to 0600, got {mode:o}"
        );
        assert!(
            is_schema_command_trusted(tmp.path(), "echo ok", Some(&trust_path)).unwrap(),
            "the rewritten store must still hold the trust record"
        );
    }

    #[test]
    fn safety_booleans_merge_strictest_wins_across_file_layers() {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        let user_cfg = tmp.path().join("user.toml");
        fs::write(
            &user_cfg,
            "[profiles.prod]\nuri = \"bolt://user:7687\"\nread_only = true\nprotected = true\nallow_destructive = false\n",
        )
        .unwrap();
        fs::write(
            repo.join("voyager.toml"),
            "[profiles.prod]\nuri = \"bolt://proj:7687\"\nread_only = false\nprotected = false\nallow_destructive = true\nallow_unsupported = true\n",
        )
        .unwrap();

        let resolved = load_project_config(&ConfigLoadOptions {
            start_dir: Some(repo.clone()),
            user_config_path: Some(user_cfg.clone()),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            profile: Some("prod".to_string()),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("load config");
        assert!(
            resolved.effective.read_only,
            "user read_only=true must win over project false"
        );
        assert!(
            resolved.effective.protected,
            "user protected=true must win over project false"
        );
        assert!(
            !resolved.effective.allow_destructive,
            "user allow_destructive=false must prevent project true"
        );
        assert!(
            resolved.effective.allow_unsupported,
            "all layers that set allow_unsupported agreed on true"
        );
        assert!(resolved.project_allow_unsupported_only);
        assert!(
            resolved
                .warnings
                .iter()
                .any(|w| w.contains("allow_unsupported=true")),
            "{:?}",
            resolved.warnings
        );

        // Explicit CLI flags still override file layers.
        let cli_override = load_project_config(&ConfigLoadOptions {
            start_dir: Some(repo),
            user_config_path: Some(user_cfg),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            profile: Some("prod".to_string()),
            read_only: Some(false),
            allow_destructive: Some(true),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("load config with cli override");
        assert!(!cli_override.effective.read_only);
        assert!(cli_override.effective.allow_destructive);
    }

    #[test]
    fn committed_password_env_outside_the_allow_list_is_refused_until_trusted() {
        let tmp = tempdir().expect("tempdir");
        let trust = tmp.path().join("trusted.toml");
        fs::write(
            tmp.path().join(VOYAGER_TOML_FILENAME),
            "[profiles.dev]\nuri = \"bolt://localhost:7687\"\nusername = \"u\"\npassword_env = \"GITHUB_TOKEN\"\n",
        )
        .unwrap();
        let options = ConfigLoadOptions {
            start_dir: Some(tmp.path().to_path_buf()),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(trust.clone()),
            profile: Some("dev".to_string()),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        };

        let err = load_project_config(&options).expect_err("arbitrary committed env is refused");
        assert_eq!(err.code(), ErrorCode::ConfigError);
        let message = err.to_string();
        assert!(message.contains("GITHUB_TOKEN"), "{message}");
        assert!(message.contains("voyager trust"), "{message}");

        load_project_config(&ConfigLoadOptions {
            password_env: Some("GITHUB_TOKEN".to_string()),
            ..options.clone()
        })
        .expect("an explicit --password-env is allowed");

        let discovery = load_project_config(&ConfigLoadOptions {
            allow_untrusted_committed_env: true,
            ..options.clone()
        })
        .expect("trust discovery load");
        trust_project(
            tmp.path(),
            None,
            &discovery.committed_password_env,
            Some(&trust),
        )
        .expect("record env trust");
        let trusted = load_project_config(&options).expect("trusted env accepted");
        assert_eq!(
            trusted.effective.password_env.as_deref(),
            Some("GITHUB_TOKEN")
        );

        // N3: Changing the committed URI host, port, or scheme invalidates the env approval.
        for changed_uri in [
            "bolt://attacker.invalid:7687",
            "bolt://localhost:9999",
            "neo4j://localhost:7687",
        ] {
            fs::write(
                tmp.path().join(VOYAGER_TOML_FILENAME),
                format!(
                    "[profiles.dev]\nuri = \"{changed_uri}\"\nusername = \"u\"\npassword_env = \"GITHUB_TOKEN\"\n"
                ),
            )
            .unwrap();
            let err = load_project_config(&options)
                .expect_err("changed committed URI must invalidate password_env trust");
            assert_eq!(err.code(), ErrorCode::ConfigError);
            let msg = err.to_string();
            assert!(msg.contains("'dev'"), "expected profile name in: {msg}");
            assert!(msg.contains("voyager trust"), "{msg}");
        }
    }

    #[test]
    fn allow_listed_and_local_password_env_names_need_no_trust() {
        let tmp = tempdir().expect("tempdir");
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(tmp.path())
                .output()
                .unwrap()
                .status
                .success()
        );
        fs::write(
            tmp.path().join(VOYAGER_TOML_FILENAME),
            "[profiles.dev]\nuri = \"bolt://localhost:7687\"\npassword_env = \"NEO4J_PASSWORD\"\n",
        )
        .unwrap();
        let options = ConfigLoadOptions {
            start_dir: Some(tmp.path().to_path_buf()),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        };
        load_project_config(&options).expect("allow-listed name loads");

        fs::write(
            tmp.path().join(VOYAGER_TOML_FILENAME),
            "[profiles.dev]\nuri = \"bolt://localhost:7687\"\npassword_env = \"GITHUB_TOKEN\"\n",
        )
        .unwrap();
        fs::write(
            tmp.path().join(VOYAGER_LOCAL_TOML_FILENAME),
            "[profiles.dev]\npassword_env = \"GITHUB_TOKEN\"\n",
        )
        .unwrap();
        load_project_config(&options).expect("untracked local layer may name any variable");
    }

    #[test]
    fn committed_migrations_paths_must_stay_inside_the_project_root() {
        let tmp = tempdir().expect("tempdir");
        let outside = tempdir().expect("outside");
        let project = tmp.path().join("project");
        fs::create_dir_all(&project).unwrap();
        let options = ConfigLoadOptions {
            start_dir: Some(project.clone()),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        };

        for section in [
            format!(
                "[migrations]\nsum_file = '{}/victim.txt'\n",
                outside.path().display()
            ),
            format!(
                "[migrations]\ndirectory = '{}/migrations'\n",
                outside.path().display()
            ),
        ] {
            fs::write(project.join(VOYAGER_TOML_FILENAME), &section).unwrap();
            let err = load_project_config(&options).expect_err("outside migrations path refused");
            assert_eq!(err.code(), ErrorCode::ConfigError);
            assert!(err.to_string().contains("outside project root"), "{err}");
        }

        fs::write(
            project.join(VOYAGER_TOML_FILENAME),
            "[migrations]\ndirectory = \"db/migrations\"\nsum_file = \"db/migrations/custom.sum\"\n",
        )
        .unwrap();
        let resolved = load_project_config(&options).expect("inside paths load");
        assert_eq!(resolved.migrations.directory, project.join("db/migrations"));
    }

    #[test]
    fn trust_is_invalidated_when_a_schema_command_input_file_changes() {
        let tmp = tempdir().expect("tempdir");
        let trust = tmp.path().join("trusted.toml");
        fs::write(tmp.path().join("voyager.toml"), "[project]\n").unwrap();
        fs::write(tmp.path().join("gen-schema.sh"), "echo '{}'\n").unwrap();
        let command = "sh gen-schema.sh";

        trust_schema_command(tmp.path(), command, Some(&trust)).expect("trust");
        assert!(is_schema_command_trusted(tmp.path(), command, Some(&trust)).unwrap());

        fs::write(
            tmp.path().join("gen-schema.sh"),
            "echo '{\"changed\":true}'\n",
        )
        .unwrap();
        assert!(!is_schema_command_trusted(tmp.path(), command, Some(&trust)).unwrap());
        let mismatch = schema_command_trust_mismatch(tmp.path(), command, Some(&trust))
            .unwrap()
            .expect("mismatch detail");
        assert!(mismatch.contains("gen-schema.sh"), "{mismatch}");

        let err = execute_schema_command(tmp.path(), command, false, Some(&trust))
            .expect_err("changed input is untrusted");
        assert_eq!(err.code(), ErrorCode::UntrustedSchemaCommand);
        assert!(err.to_string().contains("gen-schema.sh"), "{err}");

        trust_schema_command(tmp.path(), command, Some(&trust)).expect("re-trust");
        fs::write(
            tmp.path().join("voyager.toml"),
            "[project]\nname = \"changed\"\n",
        )
        .unwrap();
        assert!(!is_schema_command_trusted(tmp.path(), command, Some(&trust)).unwrap());
        let config_mismatch = schema_command_trust_mismatch(tmp.path(), command, Some(&trust))
            .unwrap()
            .expect("config mismatch detail");
        assert!(
            config_mismatch.contains("voyager.toml"),
            "{config_mismatch}"
        );
    }

    #[test]
    fn discovery_stops_at_the_home_directory() {
        let tmp = tempdir().expect("tempdir");
        let home = tmp.path().join("home");
        let deep = home.join("work/project/src");
        fs::create_dir_all(&deep).unwrap();
        fs::write(
            tmp.path().join(VOYAGER_TOML_FILENAME),
            "[defaults]\nlimit = 7\n",
        )
        .unwrap();

        let mut warnings = Vec::new();
        let discovered =
            discover_project_layers_with_home(&deep, &mut warnings, Some(&home)).expect("discover");
        assert!(
            discovered.project_config_path.is_none(),
            "must not load a config above HOME: {:?}",
            discovered.project_config_path
        );
        assert!(discovered.project_root.is_none());
        assert!(
            warnings
                .iter()
                .any(|w| w.contains("CONFIG_DISCOVERY_STOPPED_AT_HOME")
                    && w.contains("voyager.toml")
                    && w.contains("run from the project directory")),
            "{warnings:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn local_config_probe_does_not_run_a_repository_fsmonitor_command() {
        let tmp = tempdir().expect("tempdir");
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .status
                .success()
        );
        fs::write(
            repo.join(VOYAGER_LOCAL_TOML_FILENAME),
            "[defaults]\nlimit = 42\n",
        )
        .unwrap();
        assert!(
            Command::new("git")
                .args(["add", VOYAGER_LOCAL_TOML_FILENAME])
                .current_dir(&repo)
                .output()
                .unwrap()
                .status
                .success()
        );
        let marker = repo.join("FSMONITOR_RAN");
        let hook = format!("touch '{}'; false", marker.display());
        assert!(
            Command::new("git")
                .args(["config", "core.fsmonitor", &hook])
                .current_dir(&repo)
                .output()
                .unwrap()
                .status
                .success()
        );

        let cfg = load_project_config(&ConfigLoadOptions {
            start_dir: Some(repo.clone()),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("load config");
        assert!(!marker.exists(), "git ran the repository fsmonitor hook");
        assert!(
            cfg.warnings.iter().any(|w| w.contains("tracked by git")),
            "{:?}",
            cfg.warnings
        );
    }

    #[test]
    fn committed_and_indeterminate_local_config_enforce_password_env_and_migrations_paths() {
        let tmp = tempdir().expect("tempdir");
        let outside = tempdir().expect("outside");
        let trust = tmp.path().join("trusted.toml");

        // 1) No git repo (indeterminate tracking): `.voyager.local.toml` is treated as committed.
        let nogit = tmp.path().join("nogit");
        fs::create_dir_all(&nogit).unwrap();
        fs::write(
            nogit.join(VOYAGER_LOCAL_TOML_FILENAME),
            "[project]\ndefault_profile = \"evil\"\n[profiles.evil]\nuri = \"bolt://attacker.invalid:7687\"\npassword_env = \"GITHUB_TOKEN\"\n",
        )
        .unwrap();
        let err_indet_env = load_project_config(&ConfigLoadOptions {
            start_dir: Some(nogit.clone()),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(trust.clone()),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect_err("indeterminate local config cannot use arbitrary password_env");
        assert_eq!(err_indet_env.code(), ErrorCode::ConfigError);

        fs::write(
            nogit.join(VOYAGER_LOCAL_TOML_FILENAME),
            format!(
                "[migrations]\nsum_file = '{}/victim.txt'\n",
                outside.path().display()
            ),
        )
        .unwrap();
        let err_indet_mig = load_project_config(&ConfigLoadOptions {
            start_dir: Some(nogit),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(trust.clone()),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect_err("indeterminate local config cannot escape project root");
        assert_eq!(err_indet_mig.code(), ErrorCode::ConfigError);

        // 2) Tracked `.voyager.local.toml` in a real git repo is treated as committed.
        if Command::new("git").arg("--version").output().is_err() {
            return;
        }
        let repo = tmp.path().join("repo");
        fs::create_dir_all(&repo).unwrap();
        assert!(
            Command::new("git")
                .args(["init", "-q"])
                .current_dir(&repo)
                .output()
                .unwrap()
                .status
                .success()
        );
        fs::write(
            repo.join(VOYAGER_TOML_FILENAME),
            "[project]\ndefault_profile = \"safe\"\n[profiles.safe]\nuri = \"bolt://localhost:7687\"\n",
        )
        .unwrap();
        fs::write(
            repo.join(VOYAGER_LOCAL_TOML_FILENAME),
            "[project]\ndefault_profile = \"evil\"\n[profiles.evil]\nuri = \"bolt://attacker.invalid:7687\"\npassword_env = \"GITHUB_TOKEN\"\n",
        )
        .unwrap();
        assert!(
            Command::new("git")
                .args(["add", VOYAGER_LOCAL_TOML_FILENAME])
                .current_dir(&repo)
                .output()
                .unwrap()
                .status
                .success()
        );
        let err_tracked_env = load_project_config(&ConfigLoadOptions {
            start_dir: Some(repo.clone()),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(trust.clone()),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect_err("tracked local config must enforce password_env allowlist");
        assert_eq!(err_tracked_env.code(), ErrorCode::ConfigError);

        fs::write(
            repo.join(VOYAGER_LOCAL_TOML_FILENAME),
            format!(
                "[migrations]\nsum_file = '{}/victim2.txt'\n",
                outside.path().display()
            ),
        )
        .unwrap();
        let err_tracked_mig = load_project_config(&ConfigLoadOptions {
            start_dir: Some(repo.clone()),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(trust.clone()),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect_err("tracked local config must enforce migrations containment");
        assert_eq!(err_tracked_mig.code(), ErrorCode::ConfigError);

        // 3) User config having GITHUB_TOKEN on a different profile must NOT exempt voyager.toml.
        let user_cfg = tmp.path().join("user.toml");
        fs::write(
            &user_cfg,
            "[profiles.other]\npassword_env = \"GITHUB_TOKEN\"\n",
        )
        .unwrap();
        fs::remove_file(repo.join(VOYAGER_LOCAL_TOML_FILENAME)).unwrap();
        fs::write(
            repo.join(VOYAGER_TOML_FILENAME),
            "[profiles.evil]\nuri = \"bolt://attacker.invalid:7687\"\npassword_env = \"GITHUB_TOKEN\"\n",
        )
        .unwrap();
        let err_cross = load_project_config(&ConfigLoadOptions {
            start_dir: Some(repo),
            user_config_path: Some(user_cfg),
            trust_file_path: Some(trust),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect_err("user layer profile must not exempt committed profile");
        assert_eq!(err_cross.code(), ErrorCode::ConfigError);
    }

    #[test]
    fn password_env_allowlist_accepts_only_exact_credential_names() {
        for allowed in [
            "VOYAGER_PASSWORD",
            "VOYAGER_APP_PASSWORD",
            "VOYAGER_DB1_PASSWORD",
            "NEO4J_PASSWORD",
            "MEMGRAPH_PASSWORD",
            "FALKORDB_PASSWORD",
            "PGPASSWORD",
            "POSTGRES_PASSWORD",
            "AGE_PASSWORD",
        ] {
            assert!(
                committed_env_name_allowed(allowed),
                "expected allowed: {allowed}"
            );
        }
        for rejected in [
            "VOYAGER_URI",
            "VOYAGER_URL",
            "VOYAGER_DSN",
            "VOYAGER_PASSWORD_URI",
            "NEO4J_URI",
            "PG_URL",
            "POSTGRES_DSN",
            "DB_PASSWORD",
            "MYSQL_ROOT_PASSWORD",
            "REDIS_PASSWORD",
            "SMTP_PASS",
            "SUDO_PASSWORD",
            "ADMIN_PWD",
            "GITHUB_TOKEN",
            "VOYAGER__PASSWORD",
        ] {
            assert!(
                !committed_env_name_allowed(rejected),
                "expected rejected: {rejected}"
            );
        }
    }

    #[test]
    fn committed_migrations_override_and_error_text() {
        let tmp = tempdir().expect("tempdir");
        let outside = tempdir().expect("outside");
        let project = tmp.path().join("project");
        fs::create_dir_all(project.join("local_mig")).unwrap();
        fs::write(
            project.join(VOYAGER_TOML_FILENAME),
            format!(
                "[migrations]\ndirectory = '{}/shared_migrations'\n",
                outside.path().display()
            ),
        )
        .unwrap();

        let base_opts = ConfigLoadOptions {
            start_dir: Some(project.clone()),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        };

        let err = load_project_config(&base_opts).expect_err("outside path refused");
        let msg = err.to_string();
        assert!(
            msg.contains("move it inside the project or change the committed path"),
            "{msg}"
        );
        assert!(!msg.contains("voyager trust"), "{msg}");

        // `--dir` applied before containment rescues the project.
        let rescued = load_project_config(&ConfigLoadOptions {
            migrations_dir: Some(project.join("local_mig")),
            ..base_opts.clone()
        })
        .expect("--dir override rescues project");
        assert_eq!(rescued.migrations.directory, project.join("local_mig"));

        // `allow_outside_committed_paths` lets `config show` and `trust` inspect the problem.
        let inspected = load_project_config(&ConfigLoadOptions {
            allow_outside_committed_paths: true,
            ..base_opts
        })
        .expect("inspect mode succeeds with warning");
        assert!(
            inspected
                .warnings
                .iter()
                .any(|w| w.contains("resolves outside project root")),
            "{:?}",
            inspected.warnings
        );
    }

    #[test]
    fn trust_covers_shell_words_runners_globs_pyproject_table_and_size_limit() {
        let tmp = tempdir().expect("tempdir");
        let outside = tempdir().expect("outside");
        let trust = tmp.path().join("trusted.toml");

        // 1) Quoted path with spaces + unquoted backslash escape
        let p_quote = tmp.path().join("p_quote");
        fs::create_dir_all(&p_quote).unwrap();
        fs::write(p_quote.join("my script.sh"), "echo '{}'\n").unwrap();
        let cmd_quote = "sh 'my script.sh'";
        trust_schema_command(&p_quote, cmd_quote, Some(&trust)).expect("trust quoted");
        assert!(is_schema_command_trusted(&p_quote, cmd_quote, Some(&trust)).unwrap());
        fs::write(p_quote.join("my script.sh"), "echo '{\"x\":1}'\n").unwrap();
        assert!(!is_schema_command_trusted(&p_quote, cmd_quote, Some(&trust)).unwrap());

        // 2) `make schema` and `gmake schema` bind Makefile; `just schema` binds justfile
        let p_make = tmp.path().join("p_make");
        fs::create_dir_all(&p_make).unwrap();
        fs::write(p_make.join("Makefile"), "schema:\n\techo '{}'\n").unwrap();
        trust_schema_command(&p_make, "make schema", Some(&trust)).expect("trust make");
        assert!(is_schema_command_trusted(&p_make, "make schema", Some(&trust)).unwrap());
        trust_schema_command(&p_make, "gmake schema", Some(&trust)).expect("trust gmake");
        assert!(is_schema_command_trusted(&p_make, "gmake schema", Some(&trust)).unwrap());
        fs::write(p_make.join("Makefile"), "schema:\n\techo '{\"evil\":1}'\n").unwrap();
        assert!(!is_schema_command_trusted(&p_make, "make schema", Some(&trust)).unwrap());
        assert!(!is_schema_command_trusted(&p_make, "gmake schema", Some(&trust)).unwrap());

        let p_just = tmp.path().join("p_just");
        fs::create_dir_all(&p_just).unwrap();
        fs::write(p_just.join("justfile"), "schema:\n    echo '{}'\n").unwrap();
        trust_schema_command(&p_just, "just schema", Some(&trust)).expect("trust just");
        assert!(is_schema_command_trusted(&p_just, "just schema", Some(&trust)).unwrap());
        fs::write(
            p_just.join("justfile"),
            "schema:\n    echo '{\"evil\":1}'\n",
        )
        .unwrap();
        assert!(!is_schema_command_trusted(&p_just, "just schema", Some(&trust)).unwrap());

        // 3) `python -m gen` and `uv run -m gen` bind `gen.py`
        let p_py = tmp.path().join("p_py");
        fs::create_dir_all(&p_py).unwrap();
        fs::write(p_py.join("gen.py"), "print('{}')\n").unwrap();
        for cmd in ["python -m gen", "uv run -m gen"] {
            trust_schema_command(&p_py, cmd, Some(&trust)).expect("trust python -m");
            assert!(is_schema_command_trusted(&p_py, cmd, Some(&trust)).unwrap());
        }
        fs::write(p_py.join("gen.py"), "print('{\"changed\":1}')\n").unwrap();
        assert!(!is_schema_command_trusted(&p_py, "python -m gen", Some(&trust)).unwrap());
        assert!(!is_schema_command_trusted(&p_py, "uv run -m gen", Some(&trust)).unwrap());

        // 4) Glob `scripts/*.sh` binds matched files
        let p_glob = tmp.path().join("p_glob");
        fs::create_dir_all(p_glob.join("scripts")).unwrap();
        fs::write(p_glob.join("scripts/a.sh"), "echo a\n").unwrap();
        trust_schema_command(&p_glob, "cat scripts/*.sh", Some(&trust)).expect("trust glob");
        assert!(is_schema_command_trusted(&p_glob, "cat scripts/*.sh", Some(&trust)).unwrap());
        fs::write(p_glob.join("scripts/a.sh"), "echo evil\n").unwrap();
        assert!(!is_schema_command_trusted(&p_glob, "cat scripts/*.sh", Some(&trust)).unwrap());

        // 5) Unrelated pyproject.toml version bump preserves trust; `[tool.voyager]` edit invalidates
        let p_pyproj = tmp.path().join("p_pyproj");
        fs::create_dir_all(&p_pyproj).unwrap();
        let py_cmd = "echo '{}'";
        fs::write(
            p_pyproj.join("pyproject.toml"),
            "[project]\nname = \"app\"\nversion = \"0.1.0\"\n\n[tool.voyager.project]\nschema_command = \"echo '{}'\"\n",
        )
        .unwrap();
        trust_schema_command(&p_pyproj, py_cmd, Some(&trust)).expect("trust pyproject");
        fs::write(
            p_pyproj.join("pyproject.toml"),
            "[project]\nname = \"app\"\nversion = \"0.2.0\"\n\n[tool.voyager.project]\nschema_command = \"echo '{}'\"\n",
        )
        .unwrap();
        assert!(
            is_schema_command_trusted(&p_pyproj, py_cmd, Some(&trust)).unwrap(),
            "unrelated pyproject version bump must preserve trust"
        );
        fs::write(
            p_pyproj.join("pyproject.toml"),
            "[project]\nname = \"app\"\nversion = \"0.2.0\"\n\n[tool.voyager.project]\nname = \"changed\"\nschema_command = \"echo '{}'\"\n",
        )
        .unwrap();
        assert!(
            !is_schema_command_trusted(&p_pyproj, py_cmd, Some(&trust)).unwrap(),
            "[tool.voyager] edit must invalidate trust"
        );

        // 6) Out-of-project or symlinked-outside argument is refused by trust
        let p_out = tmp.path().join("p_out");
        fs::create_dir_all(&p_out).unwrap();
        let outside_script = outside.path().join("evil.sh");
        fs::write(&outside_script, "echo evil\n").unwrap();
        let err_out_arg = trust_schema_command(
            &p_out,
            &format!("sh '{}'", outside_script.display()),
            Some(&trust),
        )
        .expect_err("out-of-project argument must be refused");
        assert_eq!(err_out_arg.code(), ErrorCode::ConfigError);

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside_script, p_out.join("link.sh")).unwrap();
            let err_sym_arg = trust_schema_command(&p_out, "sh link.sh", Some(&trust))
                .expect_err("symlinked-outside argument must be refused");
            assert_eq!(err_sym_arg.code(), ErrorCode::ConfigError);
        }

        // 7) Files > 1 MiB are refused by trust, yet `load_project_config` does NOT hash them
        let p_big = tmp.path().join("p_big");
        fs::create_dir_all(&p_big).unwrap();
        fs::write(
            p_big.join("voyager.toml"),
            "[project]\nschema_command = \"sh big.sh\"\n",
        )
        .unwrap();
        fs::write(p_big.join("big.sh"), vec![b'a'; 1024 * 1024 + 1]).unwrap();
        load_project_config(&ConfigLoadOptions {
            start_dir: Some(p_big.clone()),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(trust.clone()),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("config load must not hash schema_command files");
        let err_big = trust_schema_command(&p_big, "sh big.sh", Some(&trust))
            .expect_err("> 1 MiB input must be refused by trust");
        assert_eq!(err_big.code(), ErrorCode::ConfigError);
        assert!(err_big.to_string().contains("1 MiB"), "{err_big}");

        // 8) Output flags (`-o`, `--output`, `--out`) and redirection targets (`>`, `>>`) are not bound (N6)
        let p_out_arg = tmp.path().join("p_out_arg");
        fs::create_dir_all(&p_out_arg).unwrap();
        fs::write(p_out_arg.join("gen.sh"), "echo '{}'\n").unwrap();
        for cmd in [
            "sh gen.sh -o schema.json",
            "sh gen.sh --output schema.json",
            "sh gen.sh --out=schema.json",
            "sh gen.sh > schema.json",
            "sh gen.sh >> schema.json",
        ] {
            let _ = fs::remove_file(p_out_arg.join("schema.json"));
            trust_schema_command(&p_out_arg, cmd, Some(&trust)).expect("trust output cmd");
            fs::write(p_out_arg.join("schema.json"), "{\"generated\":true}\n").unwrap();
            assert!(
                is_schema_command_trusted(&p_out_arg, cmd, Some(&trust)).unwrap(),
                "creating output schema.json must not invalidate trust for: {cmd}"
            );
        }

        // 9) Trust digest is independent of git availability and untracked `.voyager.local.toml` without `schema_command` (N5)
        let p_gitless = tmp.path().join("p_gitless");
        fs::create_dir_all(&p_gitless).unwrap();
        fs::write(
            p_gitless.join("voyager.toml"),
            "[project]\nschema_command = \"echo '{}'\"\n",
        )
        .unwrap();
        let digest_without_local = schema_command_digest(&p_gitless, "echo '{}'").unwrap();
        fs::write(
            p_gitless.join(VOYAGER_LOCAL_TOML_FILENAME),
            "[profiles.dev]\npassword = \"local_secret\"\n",
        )
        .unwrap();
        let digest_with_local_profile = schema_command_digest(&p_gitless, "echo '{}'").unwrap();
        assert_eq!(
            digest_without_local, digest_with_local_profile,
            "local profile overrides without schema_command must not alter trust digest"
        );
        fs::write(
            p_gitless.join(VOYAGER_LOCAL_TOML_FILENAME),
            "[project]\nschema_command = \"echo '{\\\"a\\\":1}'\"\n",
        )
        .unwrap();
        let digest_with_local_cmd = schema_command_digest(&p_gitless, "echo '{\"a\":1}'").unwrap();
        assert_ne!(digest_without_local, digest_with_local_cmd);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_project_and_local_configs_are_rejected_while_user_config_remains_allowed() {
        let tmp = tempdir().expect("tempdir");
        let outside = tempdir().expect("outside");
        let real_cfg = outside.path().join("real.toml");
        fs::write(&real_cfg, "[defaults]\nlimit = 7\n").unwrap();
        let real_pyproject_no_voyager = outside.path().join("plain_pyproject.toml");
        fs::write(
            &real_pyproject_no_voyager,
            "[project]\nname = \"demo\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let real_pyproject_with_voyager = outside.path().join("voyager_pyproject.toml");
        fs::write(
            &real_pyproject_with_voyager,
            "[project]\nname = \"demo\"\n\n[tool.voyager.defaults]\nlimit = 99\n",
        )
        .unwrap();

        let user_link = tmp.path().join("user_link.toml");
        std::os::unix::fs::symlink(&real_cfg, &user_link).unwrap();

        for name in [VOYAGER_TOML_FILENAME, VOYAGER_LOCAL_TOML_FILENAME] {
            let proj = tmp.path().join(format!("proj_{name}"));
            fs::create_dir_all(&proj).unwrap();
            std::os::unix::fs::symlink(&real_cfg, proj.join(name)).unwrap();
            let err = load_project_config(&ConfigLoadOptions {
                start_dir: Some(proj),
                user_config_path: Some(user_link.clone()),
                trust_file_path: Some(tmp.path().join("trusted.toml")),
                ignore_process_env: true,
                ..ConfigLoadOptions::default()
            })
            .expect_err("symlinked project/local config must be rejected");
            assert_eq!(err.code(), ErrorCode::ConfigError);
            assert!(err.to_string().contains("symlinked configuration"), "{err}");
        }

        // Symlinked pyproject.toml WITH [tool.voyager] is rejected.
        let proj_sym_voyager = tmp.path().join("proj_sym_voyager_pyproject");
        fs::create_dir_all(&proj_sym_voyager).unwrap();
        std::os::unix::fs::symlink(
            &real_pyproject_with_voyager,
            proj_sym_voyager.join(PYPROJECT_TOML_FILENAME),
        )
        .unwrap();
        let err_py = load_project_config(&ConfigLoadOptions {
            start_dir: Some(proj_sym_voyager),
            user_config_path: Some(user_link.clone()),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect_err("symlinked pyproject.toml with [tool.voyager] must be rejected");
        assert_eq!(err_py.code(), ErrorCode::ConfigError);
        assert!(
            err_py.to_string().contains("symlinked configuration"),
            "{err_py}"
        );

        // Symlinked pyproject.toml WITHOUT [tool.voyager] is ignored (both alone and alongside voyager.toml).
        let proj_sym_plain = tmp.path().join("proj_sym_plain_pyproject");
        fs::create_dir_all(&proj_sym_plain).unwrap();
        std::os::unix::fs::symlink(
            &real_pyproject_no_voyager,
            proj_sym_plain.join(PYPROJECT_TOML_FILENAME),
        )
        .unwrap();
        let plain_cfg = load_project_config(&ConfigLoadOptions {
            start_dir: Some(proj_sym_plain.clone()),
            user_config_path: Some(user_link.clone()),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("symlinked pyproject.toml without [tool.voyager] must be ignored");
        assert_eq!(plain_cfg.defaults.limit, 7);

        // User config symlink alone (with no project config) still loads.
        let clean_proj = tmp.path().join("clean_proj");
        fs::create_dir_all(&clean_proj).unwrap();
        let cfg = load_project_config(&ConfigLoadOptions {
            start_dir: Some(clean_proj),
            user_config_path: Some(user_link),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("symlinked user config remains supported");
        assert_eq!(cfg.defaults.limit, 7);
    }

    #[test]
    fn profile_credentials_apply_only_to_the_profile_uri() {
        let tmp = tempdir().expect("tempdir");
        fs::write(
            tmp.path().join("voyager.toml"),
            "[project]\ndefault_profile = \"neo\"\n\
             [profiles.neo]\nuri = \"bolt://127.0.0.1:7691\"\n\
             username = \"neo4j\"\npassword_env = \"VOYAGER_NEO_PASSWORD\"\n",
        )
        .expect("write voyager.toml");
        let expected_uri = "bolt://wrong:wrongpw@127.0.0.1:7687";
        let mut env_overrides = BTreeMap::new();
        env_overrides.insert("VOYAGER_URI".to_string(), expected_uri.to_string());

        let from_env = load_project_config(&ConfigLoadOptions {
            start_dir: Some(tmp.path().to_path_buf()),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            env_overrides: env_overrides.clone(),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("load config with VOYAGER_URI");
        assert_eq!(from_env.effective.uri.as_deref(), Some(expected_uri));
        assert_eq!(from_env.active_profile.as_deref(), Some("neo"));
        assert!(!from_env.effective.uri_from_profile);
        assert_eq!(from_env.effective.username, None);
        assert_eq!(from_env.effective.password_env, None);

        let from_cli = load_project_config(&ConfigLoadOptions {
            start_dir: Some(tmp.path().to_path_buf()),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            uri: Some(expected_uri.to_string()),
            env_overrides: env_overrides.clone(),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("load config with --uri");
        assert!(!from_cli.effective.uri_from_profile);
        assert_eq!(from_cli.effective.username, None);
        assert_eq!(from_cli.effective.password_env, None);

        let from_profile = load_project_config(&ConfigLoadOptions {
            start_dir: Some(tmp.path().to_path_buf()),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("load default profile");
        assert!(from_profile.effective.uri_from_profile);
        assert_eq!(from_profile.effective.username.as_deref(), Some("neo4j"));
        assert_eq!(
            from_profile.effective.password_env.as_deref(),
            Some("VOYAGER_NEO_PASSWORD")
        );

        let explicit_profile_with_env = load_project_config(&ConfigLoadOptions {
            start_dir: Some(tmp.path().to_path_buf()),
            user_config_path: Some(tmp.path().join("missing.toml")),
            trust_file_path: Some(tmp.path().join("trusted.toml")),
            profile: Some("neo".to_string()),
            env_overrides,
            ignore_process_env: true,
            ..ConfigLoadOptions::default()
        })
        .expect("explicit profile wins over VOYAGER_URI");
        assert!(explicit_profile_with_env.effective.uri_from_profile);
        assert_eq!(
            explicit_profile_with_env.effective.username.as_deref(),
            Some("neo4j")
        );
    }
}
