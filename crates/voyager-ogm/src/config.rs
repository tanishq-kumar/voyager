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
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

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
    /// Default identity map toggle for opt-in SDK helpers.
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
            enable_identity_map: false,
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
    /// Resolved `[ui]` section.
    pub ui: UiSection,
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
    /// `sha256:<hex>` digest of the raw `schema_command`.
    pub sha256: String,
    /// Unix epoch milliseconds when trusted.
    pub trusted_at_ms: i64,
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
        let val = unquote_env_value(raw_val.trim());
        vars.insert(key.to_string(), val);
    }
    Ok(vars)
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

fn warn_if_local_config_tracked(local_path: &Path, warnings: &mut Vec<String>) {
    let Some(parent) = local_path.parent() else {
        return;
    };
    let Some(file_name) = local_path.file_name() else {
        return;
    };
    if let Ok(output) = Command::new("git")
        .arg("ls-files")
        .arg("--error-unmatch")
        .arg(file_name)
        .current_dir(parent)
        .output()
        && output.status.success()
    {
        warnings.push(format!(
            "Local override file '{}' is tracked by git; untrack it (`git rm --cached {}`) and add it to .gitignore",
            local_path.display(),
            VOYAGER_LOCAL_TOML_FILENAME
        ));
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
}

fn discover_project_layers(
    start_dir: &Path,
    warnings: &mut Vec<String>,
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

    loop {
        if local_config_path.is_none() {
            let candidate_local = current.join(VOYAGER_LOCAL_TOML_FILENAME);
            if candidate_local.is_file() {
                warn_if_local_config_tracked(&candidate_local, warnings);
                let text = fs::read_to_string(&candidate_local).map_err(|err| {
                    Error::ConfigError(format!(
                        "Cannot read '{}': {err}",
                        candidate_local.display()
                    ))
                })?;
                local_raw = Some(parse_voyager_toml_str(&text, &candidate_local)?);
                local_config_path = Some(candidate_local);
                if project_root.is_none() {
                    project_root = Some(current.clone());
                }
            }
        }

        if project_config_path.is_none() {
            let candidate_voyager = current.join(VOYAGER_TOML_FILENAME);
            let candidate_pyproject = current.join(PYPROJECT_TOML_FILENAME);
            let has_voyager = candidate_voyager.is_file();
            let pyproject_parsed = if candidate_pyproject.is_file() {
                parse_pyproject_voyager(&candidate_pyproject)?
            } else {
                None
            };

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

        // Stop walking upward once we hit a project config file or the git repository root.
        if project_config_path.is_some() || current.join(".git").exists() {
            break;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        if parent == current {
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
    let project_profiles = discovered
        .project_raw
        .as_ref()
        .map(|r| r.profiles.clone())
        .unwrap_or_default();
    if let Some(project_raw) = discovered.project_raw {
        merge_raw_config(&mut merged, project_raw);
    }
    sources.project_config = discovered.project_config_path;

    let local_profiles = discovered
        .local_raw
        .as_ref()
        .map(|r| r.profiles.clone())
        .unwrap_or_default();
    if let Some(local_raw) = discovered.local_raw {
        merge_raw_config(&mut merged, local_raw);
    }
    sources.local_config = discovered.local_config_path;

    let project_root = discovered.project_root;

    // Resolve sections with defaults
    let raw_proj = merged.project.unwrap_or_default();
    let schema_command_trusted = match (&project_root, &raw_proj.schema_command) {
        (Some(root), Some(cmd)) => {
            is_schema_command_trusted(root, cmd, options.trust_file_path.as_deref())?
        }
        (None, Some(cmd)) => {
            is_schema_command_trusted(&start_dir, cmd, options.trust_file_path.as_deref())?
        }
        _ => false,
    };
    let project = ProjectSection {
        name: raw_proj.name,
        default_profile: raw_proj.default_profile,
        schema_command: raw_proj.schema_command,
        schema_command_trusted,
    };

    let raw_mig = merged.migrations.unwrap_or_default();
    let lock_ttl_seconds = raw_mig
        .lock_ttl_seconds
        .unwrap_or(DEFAULT_CONFIG_LOCK_TTL_SECONDS);
    if lock_ttl_seconds < MIN_CONFIG_LOCK_TTL_SECONDS {
        return Err(Error::ConfigError(format!(
            "Invalid [migrations] lock_ttl_seconds {lock_ttl_seconds}: must be at least {MIN_CONFIG_LOCK_TTL_SECONDS} seconds"
        )));
    }
    let migrations = MigrationsSection {
        directory: resolve_relative_to_root(
            project_root.as_deref(),
            raw_mig
                .directory
                .unwrap_or_else(|| PathBuf::from("migrations")),
        ),
        sum_file: raw_mig
            .sum_file
            .map(|p| resolve_relative_to_root(project_root.as_deref(), p)),
        default_target: raw_mig.default_target,
        lock_ttl_seconds,
    };

    let raw_def = merged.defaults.unwrap_or_default();
    let has_explicit_opt_level = raw_def.optimization_level.is_some();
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
        enable_identity_map: raw_def.enable_identity_map.unwrap_or(false),
        sample_size: raw_def.sample_size.unwrap_or(DEFAULT_CONFIG_SAMPLE_SIZE),
    };
    if !defaults.optimize && !has_explicit_opt_level {
        defaults.optimization_level = "none".to_string();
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

            let proj_dest_only = prof.allow_destructive
                && p.and_then(|x| x.allow_destructive) == Some(true)
                && u.and_then(|x| x.allow_destructive) != Some(true)
                && l.and_then(|x| x.allow_destructive) != Some(true);
            let proj_unsup_only = prof.allow_unsupported
                && p.and_then(|x| x.allow_unsupported) == Some(true)
                && u.and_then(|x| x.allow_unsupported) != Some(true)
                && l.and_then(|x| x.allow_unsupported) != Some(true);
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
        ui,
        codegen,
        profiles,
        warnings,
        project_allow_destructive_only,
        project_allow_unsupported_only,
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

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp_path = parent.join(format!(
        ".trusted.toml.tmp.{}.{}",
        std::process::id(),
        nanos
    ));

    let write_res = (|| -> std::io::Result<()> {
        use std::io::Write as _;
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp_path)?;
        file.write_all(body.as_bytes())?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        drop(file);
        fs::rename(&tmp_path, trust_path)?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(Error::IoError(err));
    }
    Ok(())
}

/// Returns `true` if `command` is recorded in the user trust store for `project_root`.
pub fn is_schema_command_trusted(
    project_root: &Path,
    command: &str,
    trust_file_path: Option<&Path>,
) -> Result<bool> {
    let Some(path) = trust_file_path
        .map(Path::to_path_buf)
        .or_else(default_trust_file_path)
    else {
        return Ok(false);
    };
    let store = read_trust_store(&path)?;
    let root_str = canonical_root_string(project_root);
    let digest = sha256_prefixed(command.as_bytes());
    Ok(store
        .trusted
        .iter()
        .any(|entry| entry.project_root == root_str && entry.sha256 == digest))
}

/// Records `command` for `project_root` in the user trust store.
///
/// Stores the SHA-256 digest of the raw command alongside a redacted display string so inline
/// credentials are never persisted to `trusted.toml`.
pub fn trust_schema_command(
    project_root: &Path,
    command: &str,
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
    store.trusted.retain(|entry| entry.project_root != root_str);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    store.trusted.push(TrustedCommandEntry {
        project_root: root_str,
        command: redact_command(command),
        sha256: sha256_prefixed(command.as_bytes()),
        trusted_at_ms: now_ms,
    });
    write_trust_store(&path, &store)?;
    Ok(path)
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
    if !trust_flag && !is_schema_command_trusted(project_root, command, trust_file_path)? {
        let digest = sha256_prefixed(command.as_bytes());
        return Err(Error::UntrustedSchemaCommand(format!(
            "Refusing to execute untrusted [project] schema_command '{safe_cmd}' [{digest}] in '{}'; run `voyager trust` after inspecting the config or pass `--trust-schema-command`",
            project_root.display()
        )));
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
            fs::write(&target, updated)?;
        } else {
            let header = format!(
                "[project]\nname = {:?}\nversion = \"0.1.0\"\n\n{snippet}",
                resolved_name
            );
            fs::write(&target, header)?;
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
    fs::write(&target, body)?;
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
        fs::create_dir_all(repo.join(".git")).expect(".git");
        fs::create_dir_all(&sub).expect("sub");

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
    fn env_file_is_opt_in_only() {
        let tmp = tempdir().expect("tempdir");
        let env_path = tmp.path().join(".env");
        fs::write(
            &env_path,
            "VOYAGER_PROFILE=staging\n# comment\nexport STAGING_PASS='s3cr3t'\n",
        )
        .expect("write .env");
        fs::write(
            tmp.path().join("voyager.toml"),
            "[profiles.staging]\nuri = \"bolt://localhost:7687\"\nusername = \"neo4j\"\npassword_env = \"STAGING_PASS\"\n",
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
        fs::write(
            repo.join(".voyager.local.toml"),
            "[profiles.dev]\npassword = \"local_pw\"\n",
        )
        .unwrap();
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
            start_dir: Some(repo),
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
    fn profile_credentials_apply_only_to_the_profile_uri() {
        let tmp = tempdir().expect("tempdir");
        fs::write(
            tmp.path().join("voyager.toml"),
            "[project]\ndefault_profile = \"neo\"\n\
             [profiles.neo]\nuri = \"bolt://127.0.0.1:7691\"\n\
             username = \"neo4j\"\npassword_env = \"ZZ_FIX540_NEO_PW\"\n",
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
            Some("ZZ_FIX540_NEO_PW")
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
