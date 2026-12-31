//! Database connection URI parsing and protocol resolution for Voyager OGM.

use percent_encoding::percent_decode_str;
use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use url::Url;

use crate::config::{Auth, TlsMode};
use crate::error::{NetError, Result};
use crate::redact::{RedactedParams, redact_uri, redact_userinfo};

/// Supported graph and relational wire database protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DatabaseProtocol {
    /// Neo4j / Memgraph Bolt binary wire protocol (`bolt://`, `neo4j://`).
    Bolt,
    /// PostgreSQL Frontend/Backend v3.0 wire protocol (`postgresql://`, `postgres://`).
    Postgres,
    /// Redis RESP2/RESP3 wire protocol for FalkorDB (`redis://`, `rediss://`, `falkordb://`).
    Redis,
    /// In-memory / embedded C-ABI DuckDB engine (`duckdb://`).
    DuckDb,
    /// Embedded Relate graph database (`relate://`, `relatedb://`).
    Relate,
    /// In-memory mock bridge endpoint (`mock://`).
    Mock,
}

impl DatabaseProtocol {
    /// Returns the standard default TCP port for the protocol if none is specified in the URI.
    pub fn default_port(&self) -> Option<u16> {
        match self {
            Self::Bolt => Some(7687),
            Self::Postgres => Some(5432),
            Self::Redis => Some(6379),
            Self::DuckDb | Self::Relate | Self::Mock => None,
        }
    }

    /// Returns whether this protocol requires a network socket connection.
    pub fn is_network(&self) -> bool {
        match self {
            Self::Bolt | Self::Postgres | Self::Redis => true,
            Self::DuckDb | Self::Relate | Self::Mock => false,
        }
    }

    /// Returns the Cargo feature that enables this protocol, if one is required.
    pub const fn cargo_feature(&self) -> Option<&'static str> {
        match self {
            Self::Bolt => Some("bolt"),
            Self::Postgres => Some("postgres"),
            Self::Redis => Some("redis"),
            Self::DuckDb | Self::Relate | Self::Mock => None,
        }
    }

    /// Returns whether the current build compiled support for this protocol.
    pub const fn is_enabled(&self) -> bool {
        match self {
            Self::Bolt => cfg!(feature = "bolt"),
            Self::Postgres => cfg!(feature = "postgres"),
            Self::Redis => cfg!(feature = "redis"),
            Self::DuckDb | Self::Relate | Self::Mock => true,
        }
    }

    /// Returns a clear error when the current build lacks support for this protocol.
    pub fn ensure_enabled(&self) -> Result<()> {
        match self.cargo_feature() {
            Some(feature) if !self.is_enabled() => Err(NetError::ProtocolError(format!(
                "voyager-drivers was built without the `{feature}` feature; cannot use {} connections (rebuild with --features {feature})",
                self
            ))),
            _ => Ok(()),
        }
    }
}

impl fmt::Display for DatabaseProtocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Bolt => write!(f, "Bolt"),
            Self::Postgres => write!(f, "PostgreSQL"),
            Self::Redis => write!(f, "Redis/FalkorDB"),
            Self::DuckDb => write!(f, "DuckDB"),
            Self::Relate => write!(f, "Relate"),
            Self::Mock => write!(f, "Mock"),
        }
    }
}

/// Fully parsed and normalized connection URI descriptor.
///
/// `Debug` and `Display` never print a password or token: credentials in
/// [`ParsedUri::auth`], the userinfo of [`ParsedUri::raw`], and credential-named
/// query parameters appear as `"***"`.
#[derive(Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ParsedUri {
    /// Resolved database protocol.
    pub protocol: DatabaseProtocol,
    /// Hostname or IP address (e.g. `localhost`, `127.0.0.1`, `db.example.com`).
    pub host: String,
    /// Resolved TCP port.
    pub port: Option<u16>,
    /// Extracted authentication credentials if embedded in the URI.
    pub auth: Auth,
    /// Target database catalog or graph name (e.g. `neo4j`, `postgres`, `social_graph`).
    pub database: Option<String>,
    /// Resolved TLS security mode.
    pub tls: TlsMode,
    /// Extra query parameters provided in the URI (e.g. `?routing=true&timeout=5s`).
    pub params: HashMap<String, String>,
    /// Optional backend preference extracted from prefix (e.g. `voyager+native:` or `voyager+bridge:`).
    pub backend_hint: Option<String>,
    /// Raw unparsed connection string.
    pub raw: String,
    /// Parsed Redis logical database index (`?db=N` or all-digit `/N` path segment).
    logical_db: Option<u32>,
}

/// Structured result of [`ParsedUri::parse_outcome`] so callers can distinguish missing or
/// unsupported URI schemes without inspecting error message strings.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum UriParseOutcome {
    /// URI parsed and validated successfully.
    Parsed(Box<ParsedUri>),
    /// Input was empty or had no `scheme://` separator (and was not bare `duckdb`).
    MissingScheme,
    /// Input had a syntactically valid `scheme://` not supported by Voyager.
    UnsupportedScheme(String),
}

enum UriParseError {
    MissingScheme { empty: bool },
    UnsupportedScheme(String),
    Other(NetError),
}

impl UriParseError {
    fn into_net_error(self, trimmed_raw: &str) -> NetError {
        match self {
            Self::MissingScheme { empty: true } => {
                NetError::InvalidUri("Connection URI cannot be empty".to_string())
            }
            Self::MissingScheme { empty: false } => NetError::InvalidUri(format!(
                "Malformed URI '{}': relative URL without a base",
                redact_malformed_uri(trimmed_raw)
            )),
            Self::UnsupportedScheme(other) => NetError::InvalidUri(format!(
                "Unsupported database URI scheme '{}'. Supported schemes: bolt://, neo4j://, memgraph://, postgresql://, age://, redis://, falkordb://, falkor://, valkey://, duckdb://, relate://, relatedb://, mock:// (TLS: bolt+s, bolt+ssc, neo4j+s, neo4j+ssc, memgraph+s, memgraph+ssc, postgresql+s, postgresql+ssc, age+s, age+ssc, rediss, falkordbs, valkeys)",
                other
            )),
            Self::Other(err) => err,
        }
    }
}

/// Returns whether `dialect` explicitly requests Apache AGE.
pub fn dialect_requests_age(dialect: Option<&str>) -> bool {
    dialect.is_some_and(|d| {
        matches!(
            d.trim().to_ascii_lowercase().as_str(),
            "age" | "apache_age" | "postgres_age"
        )
    })
}

fn is_postgres_scheme(scheme_lower: &str) -> bool {
    matches!(
        scheme_lower,
        "postgresql"
            | "postgres"
            | "age"
            | "postgresql+s"
            | "postgres+s"
            | "age+s"
            | "postgresql+ssc"
            | "postgres+ssc"
            | "age+ssc"
    )
}

fn parse_redis_logical_db(raw: &str) -> Option<u32> {
    if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u32>().ok()
}

fn validate_redis_ssl_cert_reqs(scheme: &str, tls: TlsMode, value: &str) -> Result<()> {
    let norm = value.to_ascii_lowercase();
    match tls {
        TlsMode::Required => {
            if norm == "required" {
                Ok(())
            } else if matches!(norm.as_str(), "none" | "optional") {
                Err(NetError::InvalidUri(format!(
                    "ssl_cert_reqs={value} does not match verified TLS ({scheme}://); remove 'ssl_cert_reqs' or use 'redis://host?tls=insecure' for unverified TLS"
                )))
            } else {
                Err(NetError::InvalidUri(format!(
                    "invalid ssl_cert_reqs value '{value}' (expected 'required' for verified TLS, or 'none' with 'redis://host?tls=insecure')"
                )))
            }
        }
        TlsMode::SelfSigned => {
            if norm == "none" {
                Ok(())
            } else if matches!(norm.as_str(), "required" | "optional") {
                Err(NetError::InvalidUri(format!(
                    "ssl_cert_reqs={value} conflicts with unverified TLS (?tls=insecure); use 'rediss://' (or '?tls=true') for verified TLS, or 'ssl_cert_reqs=none'"
                )))
            } else {
                Err(NetError::InvalidUri(format!(
                    "invalid ssl_cert_reqs value '{value}' (expected 'none' for unverified TLS, or 'required' with 'rediss://')"
                )))
            }
        }
        TlsMode::Disabled => {
            if norm == "none" {
                Ok(())
            } else if matches!(norm.as_str(), "required" | "optional") {
                Err(NetError::InvalidUri(format!(
                    "ssl_cert_reqs={value} requires TLS, which plaintext '{scheme}://' does not enable; use 'rediss://' (or '?tls=true') for verified TLS"
                )))
            } else {
                Err(NetError::InvalidUri(format!(
                    "invalid ssl_cert_reqs value '{value}' (expected 'none' on plaintext '{scheme}://', or use 'rediss://')"
                )))
            }
        }
    }
}

fn has_any_tls_param(params: &HashMap<String, String>) -> bool {
    crate::tls::TLS_PARAMETERS
        .iter()
        .any(|key| params.contains_key(*key))
}

fn first_non_empty_param<'a>(
    params: &'a HashMap<String, String>,
    keys: &[&str],
) -> Option<&'a str> {
    keys.iter().find_map(|key| {
        params
            .get(*key)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    })
}

pub(crate) fn rewrite_empty_pg_host_for_url(trimmed: &str) -> std::borrow::Cow<'_, str> {
    let Some((scheme_raw, rest)) = trimmed.split_once("://") else {
        return std::borrow::Cow::Borrowed(trimmed);
    };
    if !is_postgres_scheme(&scheme_raw.to_ascii_lowercase()) {
        return std::borrow::Cow::Borrowed(trimmed);
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
    let (userinfo_len, hostport) = match authority.rsplit_once('@') {
        Some((user, hp)) => (user.len() + 1, hp),
        None => (0, authority),
    };
    if hostport.is_empty() || hostport.starts_with(':') {
        let insert_at = scheme_raw.len() + 3 + userinfo_len;
        return std::borrow::Cow::Owned(format!(
            "{}localhost{}",
            &trimmed[..insert_at],
            &trimmed[insert_at..]
        ));
    }
    std::borrow::Cow::Borrowed(trimmed)
}

impl ParsedUri {
    /// Parses a raw connection URI string into a structured `ParsedUri`.
    ///
    /// # Supported Schemes & Optional Prefixes
    /// - Standard: `bolt://`, `neo4j://`, `memgraph://`, `postgresql://`, `age://`, `redis://`, `falkordb://`, `duckdb://`
    /// - Optional JDBC/SQLAlchemy-style namespace prefixes:
    ///   - `voyager:bolt://...`
    ///   - `voyager+native:bolt://...` (explicit native Rust engine hint)
    ///   - `voyager+bridge:bolt://...` (explicit Python driver bridge hint)
    ///   - `vn:bolt://...` / `voy:bolt://...` (shorthands for voyager-drivers, native engine)
    pub fn parse(raw_uri: &str) -> Result<Self> {
        let trimmed = raw_uri.trim();
        Self::parse_internal(trimmed).map_err(|e| e.into_net_error(trimmed))
    }

    /// Parses a raw connection URI string, returning a structured [`UriParseOutcome`] for
    /// missing or unsupported schemes instead of requiring callers to inspect error text.
    pub fn parse_outcome(raw_uri: &str) -> Result<UriParseOutcome> {
        let trimmed = raw_uri.trim();
        match Self::parse_internal(trimmed) {
            Ok(parsed) => Ok(UriParseOutcome::Parsed(Box::new(parsed))),
            Err(UriParseError::MissingScheme { .. }) => Ok(UriParseOutcome::MissingScheme),
            Err(UriParseError::UnsupportedScheme(scheme)) => {
                Ok(UriParseOutcome::UnsupportedScheme(scheme))
            }
            Err(UriParseError::Other(err)) => Err(err),
        }
    }

    fn parse_internal(raw_trimmed: &str) -> std::result::Result<Self, UriParseError> {
        if raw_trimmed.is_empty() {
            return Err(UriParseError::MissingScheme { empty: true });
        }

        // Handle optional JDBC/SQLAlchemy-style namespace prefix
        let (trimmed, backend_hint) = strip_uri_prefix(raw_trimmed);
        let backend_hint = backend_hint.map(str::to_string);

        // Handle bare "duckdb" shorthand
        if trimmed.eq_ignore_ascii_case("duckdb") {
            return Ok(Self {
                protocol: DatabaseProtocol::DuckDb,
                host: "localhost".to_string(),
                port: None,
                auth: Auth::None,
                database: None,
                tls: TlsMode::Disabled,
                params: HashMap::new(),
                backend_hint,
                raw: raw_trimmed.to_string(),
                logical_db: None,
            });
        }

        if !trimmed.contains("://") {
            return Err(UriParseError::MissingScheme {
                empty: trimmed.is_empty(),
            });
        }

        // Handle embedded file-or-memory schemes (`duckdb://`, `relate://`, `relatedb://`)
        // whose authority may be `:memory:` or a filesystem path with optional query parameters.
        if let Some((scheme_raw, rest)) = trimmed.split_once("://") {
            let scheme = scheme_raw.to_ascii_lowercase();
            if matches!(scheme.as_str(), "duckdb" | "relate" | "relatedb") {
                let protocol = if scheme == "duckdb" {
                    DatabaseProtocol::DuckDb
                } else {
                    DatabaseProtocol::Relate
                };
                if rest.contains('#') {
                    return Err(UriParseError::Other(NetError::InvalidUri(
                        "Malformed URI: embedded URIs do not support '#' fragments; use '%23' for a literal '#' in the path or query".to_string(),
                    )));
                }
                let (path_raw, query_raw) = match rest.split_once('?') {
                    Some((p, q)) => (p, Some(q)),
                    None => (rest, None),
                };
                let path_decoded = decode_uri_component(path_raw, "database or graph name")
                    .map_err(UriParseError::Other)?;
                let db_name = if path_decoded.is_empty() || path_decoded == ":memory:" {
                    None
                } else {
                    Some(path_decoded)
                };
                let mut params: HashMap<String, String> = HashMap::new();
                if let Some(q) = query_raw {
                    for (k, v) in url::form_urlencoded::parse(q.as_bytes()) {
                        insert_query_param(&mut params, &k, &v, false)
                            .map_err(UriParseError::Other)?;
                    }
                }
                let tls = crate::tls::resolve_uri_tls(&scheme, TlsMode::Disabled, &params)
                    .map_err(UriParseError::Other)?;
                if tls != TlsMode::Disabled || has_any_tls_param(&params) {
                    return Err(UriParseError::Other(NetError::InvalidUri(format!(
                        "Embedded {protocol} URIs ({scheme}://) do not support TLS"
                    ))));
                }
                return Ok(Self {
                    protocol,
                    host: "localhost".to_string(),
                    port: None,
                    auth: Auth::None,
                    database: db_name,
                    tls: TlsMode::Disabled,
                    params,
                    backend_hint,
                    raw: raw_trimmed.to_string(),
                    logical_db: None,
                });
            }
        }

        reject_unencoded_password(trimmed).map_err(UriParseError::Other)?;

        if let Some((scheme_raw, rest)) = trimmed.split_once("://")
            && is_postgres_scheme(&scheme_raw.to_ascii_lowercase())
        {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or(rest);
            let hostport = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
            if hostport.contains(',') {
                return Err(UriParseError::Other(NetError::InvalidUri(
                    "Multi-host PostgreSQL URIs are not supported (single host only); pass an existing psycopg connection to create_bridge for multi-host failover".to_string(),
                )));
            }
        }

        // `mock://` and PostgreSQL Unix-socket URIs (`postgresql:///db`, `postgresql://u@/db`)
        // may omit their host; supply `localhost` only for `Url::parse` while keeping `raw` untouched.
        let parse_target: std::borrow::Cow<'_, str> = if let Some((scheme_raw, rest)) =
            trimmed.split_once("://")
            && scheme_raw.eq_ignore_ascii_case("mock")
            && (rest.is_empty() || rest.starts_with(['?', '/', '#']))
        {
            std::borrow::Cow::Owned(format!("mock://localhost{rest}"))
        } else {
            rewrite_empty_pg_host_for_url(trimmed)
        };

        let parsed = Url::parse(&parse_target).map_err(|e| {
            UriParseError::Other(NetError::InvalidUri(format!(
                "Malformed URI '{}': {}",
                redact_malformed_uri(trimmed),
                e
            )))
        })?;

        let scheme = parsed.scheme().to_lowercase();
        let (protocol, default_tls) = match scheme.as_str() {
            "bolt" | "neo4j" | "memgraph" => (DatabaseProtocol::Bolt, TlsMode::Disabled),
            "bolt+s" | "neo4j+s" | "memgraph+s" => (DatabaseProtocol::Bolt, TlsMode::Required),
            "bolt+ssc" | "neo4j+ssc" | "memgraph+ssc" => {
                (DatabaseProtocol::Bolt, TlsMode::SelfSigned)
            }
            "postgresql" | "postgres" | "age" => (DatabaseProtocol::Postgres, TlsMode::Disabled),
            "postgresql+s" | "postgres+s" | "age+s" => {
                (DatabaseProtocol::Postgres, TlsMode::Required)
            }
            "postgresql+ssc" | "postgres+ssc" | "age+ssc" => {
                (DatabaseProtocol::Postgres, TlsMode::SelfSigned)
            }
            "redis" | "falkordb" | "falkor" | "valkey" => {
                (DatabaseProtocol::Redis, TlsMode::Disabled)
            }
            "rediss" | "falkordbs" | "valkeys" => (DatabaseProtocol::Redis, TlsMode::Required),
            "duckdb" => (DatabaseProtocol::DuckDb, TlsMode::Disabled),
            "relate" | "relatedb" => (DatabaseProtocol::Relate, TlsMode::Disabled),
            "mock" => (DatabaseProtocol::Mock, TlsMode::Disabled),
            other => {
                return Err(UriParseError::UnsupportedScheme(other.to_string()));
            }
        };

        let host = parsed.host_str().unwrap_or("localhost").to_string();
        let port = parsed.port().or_else(|| protocol.default_port());

        // Extract authentication from URI userInfo. `url` keeps userinfo percent-encoded,
        // so decode each component exactly once before it reaches the wire protocol.
        let username =
            decode_uri_component(parsed.username(), "user name").map_err(UriParseError::Other)?;
        let password = parsed
            .password()
            .map(|password| decode_uri_component(password, "password"))
            .transpose()
            .map_err(UriParseError::Other)?;
        let auth = if !username.is_empty() || password.is_some() {
            Auth::Basic {
                username,
                password: password.unwrap_or_default(),
                realm: None,
            }
        } else {
            Auth::None
        };

        // Extract query parameters. TLS and Voyager parameter names are matched case-insensitively
        // (stored lower-cased), and a TLS parameter given twice must repeat the same value.
        let is_redis = protocol == DatabaseProtocol::Redis;
        let mut params: HashMap<String, String> = HashMap::new();
        for (k, v) in parsed.query_pairs() {
            insert_query_param(&mut params, &k, &v, is_redis).map_err(UriParseError::Other)?;
        }

        if is_redis
            && let Some(db_str) = params.get("db")
            && parse_redis_logical_db(db_str).is_none()
        {
            return Err(UriParseError::Other(NetError::InvalidUri(format!(
                "Invalid Redis logical database '?db={db_str}': expected an integer between 0 and {}",
                u32::MAX
            ))));
        }

        // Database catalog / graph extraction. Decode the path once as UTF-8 so a
        // percent-encoded graph name (for example `/graph%20name`) selects the
        // decoded name rather than a literal percent-encoded key.
        let path = decode_uri_component(
            parsed.path().trim_start_matches('/'),
            "database or graph name",
        )
        .map_err(UriParseError::Other)?;
        let logical_db = if is_redis {
            parse_redis_logical_db(&path)
        } else {
            None
        };
        let mut database = if !path.is_empty() { Some(path) } else { None };

        // Override the target database if ?database= is present. For Redis/FalkorDB,
        // ?graph= selects the graph database and therefore also sets `database`.
        // For PostgreSQL/AGE, ?graph= / ?graph_name= name a graph inside the connected
        // catalog (either a SQL/PGQ property graph or an Apache AGE graph); they must
        // not replace the database sent in the startup message. They stay available in
        // `params` for introspection and graph selection.
        if let Some(db_param) = first_non_empty_param(&params, &["database"]) {
            database = Some(db_param.to_string());
        } else if is_redis
            && let Some(graph_param) = first_non_empty_param(&params, &["graph", "graph_name"])
        {
            database = Some(graph_param.to_string());
        }

        // Resolve the TLS mode from the scheme and the TLS parameters (?ssl=, ?tls=,
        // ?sslmode=, ?sslrootcert=system). A parameter may strengthen a TLS scheme but never
        // weaken it, and contradictory parameters are rejected.
        let tls = crate::tls::resolve_uri_tls(&scheme, default_tls, &params)
            .map_err(UriParseError::Other)?;
        if is_redis && let Some(cert_reqs) = params.get("ssl_cert_reqs") {
            validate_redis_ssl_cert_reqs(&scheme, tls, cert_reqs).map_err(UriParseError::Other)?;
        }
        if protocol == DatabaseProtocol::Mock
            && (tls != TlsMode::Disabled || has_any_tls_param(&params))
        {
            return Err(UriParseError::Other(NetError::InvalidUri(
                "Mock URIs (mock://) do not support TLS".to_string(),
            )));
        }

        protocol.ensure_enabled().map_err(UriParseError::Other)?;

        Ok(Self {
            protocol,
            host,
            port,
            auth,
            database,
            tls,
            params,
            backend_hint,
            raw: raw_trimmed.to_string(),
            logical_db,
        })
    }

    /// Returns the socket address format `host:port` (or `[host]:port` for IPv6).
    pub fn socket_addr(&self) -> String {
        match self.port {
            Some(p) => {
                if self.host.contains(':') && !self.host.starts_with('[') {
                    format!("[{}]:{}", self.host, p)
                } else {
                    format!("{}:{}", self.host, p)
                }
            }
            None => self.host.clone(),
        }
    }

    /// Returns the lowercase URI scheme after stripping any Voyager namespace prefix.
    pub fn scheme(&self) -> String {
        let (trimmed, _) = strip_uri_prefix(self.raw.trim());
        if trimmed.eq_ignore_ascii_case("duckdb") {
            return "duckdb".to_string();
        }
        trimmed
            .split_once("://")
            .map(|(scheme, _)| scheme.to_ascii_lowercase())
            .unwrap_or_default()
    }

    /// Returns the resolved graph name from `?graph=` / `?graph_name=`, falling back
    /// to `database` on Redis/FalkorDB URIs.
    pub fn graph_name(&self) -> Option<&str> {
        if let Some(graph) = first_non_empty_param(&self.params, &["graph", "graph_name"]) {
            return Some(graph);
        }
        if self.protocol == DatabaseProtocol::Redis {
            return self.database.as_deref().filter(|value| !value.is_empty());
        }
        None
    }

    /// Returns the Redis logical database index (`?db=N` wins; otherwise an all-digit
    /// path segment `/N`), or `None` when unset or not a Redis/FalkorDB URI.
    pub fn logical_database(&self) -> Option<u32> {
        if self.protocol != DatabaseProtocol::Redis {
            return None;
        }
        if let Some(db_str) = self.params.get("db") {
            return parse_redis_logical_db(db_str);
        }
        self.logical_db
    }

    /// Returns whether the URI explicitly names FalkorDB through the
    /// `falkordb://`, `falkordbs://`, or `falkor://` scheme, optionally behind a
    /// documented Voyager namespace prefix (for example `voyager:falkordb://` or
    /// `voyager+native:falkordbs://`). Plain `redis://`/`rediss://` and
    /// `valkey://` URIs return `false`.
    pub fn targets_falkordb(&self) -> bool {
        let (trimmed, _) = strip_uri_prefix(self.raw.trim());
        let Some((scheme, _)) = trimmed.split_once("://") else {
            return false;
        };
        scheme.eq_ignore_ascii_case("falkordb")
            || scheme.eq_ignore_ascii_case("falkordbs")
            || scheme.eq_ignore_ascii_case("falkor")
    }

    /// Whether this PostgreSQL URI explicitly targets Apache AGE: an `age://`, `age+s://`,
    /// or `age+ssc://` scheme (optionally behind a `voyager:`-style prefix), `?age`, or
    /// `?dialect=age`.
    ///
    /// PostgreSQL URIs carrying `?graph=` or `?graph_name=` without an explicit AGE
    /// indicator return `false` so SQL/PGQ property-graph URIs do not trigger `LOAD 'age'`.
    pub fn uses_age(&self) -> bool {
        if self.protocol != DatabaseProtocol::Postgres {
            return false;
        }
        let scheme = self.raw.trim().split("://").next().unwrap_or_default();
        let scheme = scheme.rsplit(':').next().unwrap_or(scheme);
        scheme.eq_ignore_ascii_case("age")
            || scheme.eq_ignore_ascii_case("age+s")
            || scheme.eq_ignore_ascii_case("age+ssc")
            || self.params.iter().any(|(key, value)| {
                key.eq_ignore_ascii_case("age")
                    || (key.eq_ignore_ascii_case("dialect") && value.eq_ignore_ascii_case("age"))
            })
    }
}

/// Inserts a query parameter while keeping TLS and Voyager parameter keys lower-cased
/// and rejecting duplicate TLS parameters with conflicting values.
fn insert_query_param(
    params: &mut HashMap<String, String>,
    k: &str,
    v: &str,
    is_redis: bool,
) -> Result<()> {
    let lower = k.to_ascii_lowercase();
    if crate::tls::TLS_PARAMETERS.contains(&lower.as_str()) {
        if let Some(previous) = params.get(&lower)
            && *previous != v
        {
            return Err(NetError::InvalidUri(format!(
                "TLS parameter '{lower}' is given more than once with different values ('{previous}' and '{v}')"
            )));
        }
        params.insert(lower, v.to_string());
    } else if matches!(
        lower.as_str(),
        "database" | "graph" | "graph_name" | "age" | "dialect"
    ) || (is_redis && matches!(lower.as_str(), "db" | "ssl_cert_reqs"))
    {
        if is_redis
            && lower == "ssl_cert_reqs"
            && let Some(previous) = params.get(&lower)
            && !previous.eq_ignore_ascii_case(v)
        {
            return Err(NetError::InvalidUri(format!(
                "TLS parameter 'ssl_cert_reqs' is given more than once with different values ('{previous}' and '{v}')"
            )));
        }
        params.insert(lower, v.to_string());
    } else {
        params.insert(k.to_string(), v.to_string());
    }
    Ok(())
}

/// Strips a documented Voyager namespace prefix and reports the backend hint it implies.
fn strip_uri_prefix(trimmed: &str) -> (&str, Option<&'static str>) {
    if let Some(rest) = trimmed.strip_prefix("voyager+native:") {
        (rest.trim(), Some("native"))
    } else if let Some(rest) = trimmed.strip_prefix("voyager+bridge:") {
        (rest.trim(), Some("bridge"))
    } else if let Some(rest) = trimmed.strip_prefix("voyager-drivers:") {
        (rest.trim(), Some("native"))
    } else if let Some(rest) = trimmed.strip_prefix("voyager:") {
        (rest.trim(), None)
    } else if let Some(rest) = trimmed
        .strip_prefix("vn:")
        .or_else(|| trimmed.strip_prefix("voy:"))
    {
        (rest.trim(), Some("native"))
    } else {
        (trimmed, None)
    }
}

impl FromStr for ParsedUri {
    type Err = NetError;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl fmt::Debug for ParsedUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ParsedUri")
            .field("protocol", &self.protocol)
            .field("host", &self.host)
            .field("port", &self.port)
            .field("auth", &self.auth)
            .field("database", &self.database)
            .field("tls", &self.tls)
            .field("params", &RedactedParams(&self.params))
            .field("backend_hint", &self.backend_hint)
            .field("raw", &redact_uri(&self.raw))
            .finish()
    }
}

impl fmt::Display for ParsedUri {
    /// Shows the URI with any user name and password replaced by `***`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}) [db: {:?}, tls: {:?}]",
            redact_uri(&self.raw),
            self.protocol,
            self.database,
            self.tls
        )
    }
}

fn decode_uri_component(value: &str, component: &str) -> Result<String> {
    percent_decode_str(value)
        .decode_utf8()
        .map(|decoded| decoded.into_owned())
        .map_err(|_| {
            NetError::InvalidUri(format!(
                "Malformed URI: the percent-encoded {component} is not valid UTF-8"
            ))
        })
}

fn unencoded_password_error(character: char) -> NetError {
    let encoded = match character {
        '#' => "%23",
        '/' => "%2F",
        '?' => "%3F",
        '@' => "%40",
        _ => "percent-encoding",
    };
    NetError::InvalidUri(format!(
        "Malformed URI: the password contains an unencoded '{character}'; percent-encode special characters in the password (use {encoded} for '{character}')"
    ))
}

/// Rejects an unencoded `@`, `#`, `/`, or `?` in a URI userinfo password across all schemes.
///
/// Those characters split the URI authority into a fake host, path, query, or fragment, so a
/// password containing one is rejected before URL parsing. The error message never includes
/// the URI, the password, or any fragment of either.
fn reject_unencoded_password(raw: &str) -> Result<()> {
    let Some((_, rest)) = raw.split_once("://") else {
        return Ok(());
    };
    if let Some((_, offending)) = crate::redact::find_malformed_userinfo(rest) {
        return Err(unencoded_password_error(offending));
    }
    Ok(())
}

/// Redacts a URI that failed to parse. `redact_uri` masks only the password and keeps the
/// user name, but when a password contains unencoded delimiters that split the authority,
/// everything from the scheme separator (or the start) through the last `@` is masked.
/// Known-scheme URIs nested in the remaining text are then masked as well, so the result
/// never shows more than that baseline masking does.
fn redact_malformed_uri(uri: &str) -> String {
    let userinfo_redacted = redact_userinfo(uri);
    let after_scheme = uri.find("://").map(|pos| &uri[pos + 3..]);
    let has_split_at_before_query = after_scheme
        .filter(|rest| !rest.starts_with('['))
        .map(|rest| {
            let before_query = rest.split(['?', '#']).next().unwrap_or(rest);
            let auth_end = before_query.find('/').unwrap_or(before_query.len());
            before_query[auth_end..].contains('@')
        })
        .unwrap_or(false);

    if (userinfo_redacted == uri && !after_scheme.is_some_and(|rest| rest.starts_with('[')))
        || has_split_at_before_query
    {
        let base_masked = redact_uri(&redact_credentials(uri));
        crate::redact::redact_uri_credentials(&base_masked)
    } else {
        let mut redacted = redact_uri(&userinfo_redacted);
        if let Some(pos) = redacted.find("://") {
            let (head, tail) = redacted.split_at(pos + 3);
            let tail_redacted = crate::redact::redact_uri_credentials(tail);
            if tail_redacted != tail {
                redacted = format!("{head}{tail_redacted}");
            }
        }
        redacted
    }
}

/// Replaces the user information (user name and password) of a URI with `***` so a
/// malformed URI can appear in errors without exposing credentials. Everything between
/// the first `://` (or the start of the string) and the last `@` is replaced.
fn redact_credentials(uri: &str) -> String {
    let Some(at) = uri.rfind('@') else {
        return uri.to_string();
    };
    let start = uri.find("://").map_or(0, |index| index + 3);
    if start > at {
        return uri.to_string();
    }
    format!("{}***{}", &uri[..start], &uri[at..])
}

/// Applies optional `username` and `password` overrides onto a connection URI string,
/// preserving any Voyager namespace prefix (`voyager:`, `voyager+native:`, `voyager+bridge:`, etc.).
pub fn inject_uri_credentials(
    raw_uri: &str,
    username: Option<&str>,
    password: Option<&str>,
) -> Result<String> {
    let trimmed = raw_uri.trim();
    if username.is_none() && password.is_none() {
        return Ok(trimmed.to_string());
    }

    let prefixes = [
        "voyager+native:",
        "voyager+bridge:",
        "voyager-drivers:",
        "voyager:",
        "vn:",
        "voy:",
    ];
    let mut prefix = "";
    let mut rest = trimmed;
    for candidate in prefixes {
        if let Some(after) = trimmed.strip_prefix(candidate) {
            prefix = candidate;
            rest = after.trim();
            break;
        }
    }

    if rest.starts_with("duckdb://") || rest == "duckdb" {
        return Ok(trimmed.to_string());
    }

    let parse_target = rewrite_empty_pg_host_for_url(rest);
    let mut parsed = Url::parse(&parse_target).map_err(|e| {
        NetError::InvalidUri(format!(
            "Malformed URI '{}': {}",
            redact_malformed_uri(rest),
            e
        ))
    })?;

    if let Some(user) = username {
        let escaped_user = user.replace('%', "%25");
        parsed.set_username(&escaped_user).map_err(|_| {
            NetError::InvalidUri("URI scheme does not support a username".to_string())
        })?;
    }
    if let Some(pass) = password {
        if parsed.username().is_empty() {
            return Err(NetError::InvalidUri(
                "A password requires a username in the URI or profile".to_string(),
            ));
        }
        let escaped_pass = pass.replace('%', "%25");
        parsed.set_password(Some(&escaped_pass)).map_err(|_| {
            NetError::InvalidUri("URI scheme does not support a password".to_string())
        })?;
    }

    Ok(format!("{prefix}{parsed}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_protocol_available(uri: &str, expected: DatabaseProtocol, feature: &str) {
        match ParsedUri::parse(uri) {
            Ok(parsed) => assert_eq!(parsed.protocol, expected),
            Err(NetError::ProtocolError(message)) => {
                assert!(!expected.is_enabled());
                assert!(
                    message.contains(&format!("`{feature}` feature")),
                    "error does not name the missing feature: {message}"
                );
            }
            Err(other) => panic!("unexpected parse error for {uri}: {other}"),
        }
    }

    /// A value distinctive enough that an accidental leak is unmistakable.
    const SECRET: &str = "s3cr3t-326";

    #[cfg(feature = "bolt")]
    #[test]
    fn debug_and_display_redact_uri_userinfo() {
        let parsed =
            ParsedUri::parse(&format!("bolt://neo4j:{SECRET}@db:7687/movies")).expect("parse URI");

        let debug = format!("{parsed:?}");
        assert!(!debug.contains(SECRET), "{debug}");
        assert!(debug.contains("password: \"***\""), "{debug}");
        assert!(debug.contains("bolt://neo4j:***@db:7687/movies"), "{debug}");
        assert!(debug.contains("host: \"db\""), "{debug}");

        let display = format!("{parsed}");
        assert!(!display.contains(SECRET), "{display}");
        assert!(
            display.contains("bolt://neo4j:***@db:7687/movies"),
            "{display}"
        );
    }

    #[cfg(feature = "bolt")]
    #[test]
    fn debug_redacts_sensitive_query_parameters() {
        let parsed = ParsedUri::parse(&format!("neo4j://db:7687?token={SECRET}&database=movies"))
            .expect("parse URI");
        let rendered = format!("{parsed:?}");
        assert!(!rendered.contains(SECRET), "{rendered}");
        assert!(rendered.contains("\"token\": \"***\""), "{rendered}");
        assert!(rendered.contains("\"database\": \"movies\""), "{rendered}");
    }

    #[cfg(feature = "bolt")]
    #[test]
    fn malformed_uri_error_redacts_userinfo() {
        let error = ParsedUri::parse(&format!("bolt://neo4j:{SECRET}@db:not-a-port"))
            .expect_err("port is not a number");
        let rendered = error.to_string();
        assert!(!rendered.contains(SECRET), "{rendered}");
        assert!(
            rendered.contains("bolt://neo4j:***@db:not-a-port"),
            "{rendered}"
        );

        let slash_err = ParsedUri::parse(&format!(
            "bolt://neo4j:pa/ss{SECRET}@db:not-a-port?token=tok{SECRET}"
        ))
        .expect_err("an unencoded slash in the password is refused before parsing");
        let slash_rendered = slash_err.to_string();
        assert!(!slash_rendered.contains(SECRET), "{slash_rendered}");
        assert!(
            slash_rendered.contains("percent-encode"),
            "{slash_rendered}"
        );

        let token_err = ParsedUri::parse(&format!(
            "bolt://neo4j:{SECRET}@db:not-a-port?token=tok{SECRET}"
        ))
        .expect_err("port is not a number");
        let token_rendered = token_err.to_string();
        assert!(!token_rendered.contains(SECRET), "{token_rendered}");
        assert!(token_rendered.contains("token=***"), "{token_rendered}");
    }

    #[test]
    fn redact_malformed_uri_hides_user_information() {
        assert_eq!(
            redact_malformed_uri("postgresql://user:SECRET@h:5432/db"),
            "postgresql://user:***@h:5432/db"
        );
        assert_eq!(
            redact_malformed_uri("vn:bolt://neo4j:pa/ss@word@h:7687?x=1"),
            "vn:bolt://***@h:7687?x=1"
        );
        assert_eq!(redact_malformed_uri("bolt://h:7687"), "bolt://h:7687");
        assert_eq!(redact_malformed_uri("bolt:user:pw@h"), "***@h");
    }

    #[test]
    fn redact_malformed_uri_preserves_baseline_masking() {
        fn base_redact_malformed_uri(uri: &str) -> String {
            let userinfo_redacted = redact_userinfo(uri);
            let after_scheme = uri.find("://").map(|pos| &uri[pos + 3..]);
            let has_split_at_before_query = after_scheme
                .filter(|rest| !rest.starts_with('['))
                .map(|rest| {
                    let before_query = rest.split(['?', '#']).next().unwrap_or(rest);
                    let auth_end = before_query.find('/').unwrap_or(before_query.len());
                    before_query[auth_end..].contains('@')
                })
                .unwrap_or(false);

            if (userinfo_redacted == uri && !after_scheme.is_some_and(|rest| rest.starts_with('[')))
                || has_split_at_before_query
            {
                redact_uri(&redact_credentials(uri))
            } else {
                redact_uri(&userinfo_redacted)
            }
        }

        const OUTER: &str = "OUTERSECRET";
        const INNER: &str = "INNERSECRET";

        let mut cases: Vec<String> = vec![
            // Representative inputs from review
            "bolt://localhost:99999/db?token=x&redirect=postgresql://u:INNERSECRET@h".to_string(),
            "bolt://u:OUTERSECRET@localhost:99999/db/path@example.com?token=x&next=postgresql://u:INNERSECRET@h".to_string(),
            "bolt://localhost:99999/#cb=postgresql://u:INNERSECRET@h&token=x".to_string(),
            "bolt://localhost:99999/db/OUTERSECRET@example.com?token=x".to_string(),
            // Multiple '@', '@' in password, percent-encoding, IPv6, empty user, unicode, missing scheme
            "mysql://u:OUTERSECRET@host:99999/db?token=x&next=postgresql://u:INNERSECRET@h".to_string(),
            "bolt://user:pa@ss@127.0.0.1:99999/db?token=x".to_string(),
            "bolt://user:pa%40ssOUTERSECRET@127.0.0.1:99999/db?token=x".to_string(),
            "bolt://user%40name:OUTERSECRET%2Fpw@127.0.0.1:99999/db?token=x".to_string(),
            "bolt://user:@127.0.0.1:99999/db?token=x".to_string(),
            "bolt://:OUTERSECRET@127.0.0.1:99999/db?token=x".to_string(),
            "bolt://üser:pässwördOUTERSECRET@127.0.0.1:99999/db?token=x".to_string(),
            "bolt://üser:pässOUTERSECRET@127.0.0.1:99999/db?token=x&next=postgresql://u:INNERSECRET@h".to_string(),
            "bolt:user:OUTERSECRET@h?token=x".to_string(),
            "user:OUTERSECRET@h?token=x".to_string(),
            "bolt://[::1]:99999/db?token=x&next=postgresql://u:INNERSECRET@h".to_string(),
            "bolt://u:OUTERSECRET@[::1]:99999/db?token=x".to_string(),
            format!("vn:bolt://localhost:99999/db?token=x&next=postgresql://u:{INNER}@h"),
            format!("voyager+bridge:bolt://localhost:99999/db?token=x&next=postgresql://u:{INNER}@h"),
            format!("bolt://user:pa/ss{OUTER}@db:99999?token=x"),
            format!("bolt://user:pa?ss{OUTER}@db:99999?token=x"),
            format!("bolt://user:pa#ss{OUTER}@db:99999?token=x"),
            format!("bolt://user:99999/x@db?token=x&next=bolt://u:{INNER}@h"),
        ];

        let outer_schemes = [
            "bolt",
            "neo4j",
            "postgresql",
            "age",
            "redis",
            "falkordb",
            "duckdb",
            "http",
            "bolt+s",
            "mysql",
            "custom",
        ];
        let inner_uris = [
            format!("postgresql://u:{INNER}@h"),
            format!("bolt://u:{INNER}@h"),
            format!("age://u:{INNER}@h"),
            format!("redis://u:{INNER}@h"),
            format!("mysql://u:{INNER}@h"),
        ];
        for scheme in outer_schemes {
            for inner in &inner_uris {
                cases.push(format!(
                    "{scheme}://localhost:99999/db?token=x&redirect={inner}"
                ));
                cases.push(format!("{scheme}://localhost:99999/#cb={inner}&token=x"));
                cases.push(format!("{scheme}://localhost:99999/db/{inner}?token=x"));
                cases.push(format!(
                    "{scheme}://u:{OUTER}@localhost:99999/db/path@example.com?token=x&next={inner}"
                ));
                cases.push(format!(
                    "{scheme}://u:{OUTER}@localhost:99999/db?token=x&next={inner}"
                ));
                cases.push(format!("{scheme}://[::1]:99999/db?token=x&next={inner}"));
                cases.push(format!(
                    "{scheme}://:{OUTER}@localhost:99999/db?token=x&next={inner}"
                ));
            }
        }

        let markers = [
            INNER,
            OUTER,
            "pa@ss",
            "pa%40ss",
            "pässwörd",
            "päss",
            "OUTERSECRET%2Fpw",
        ];
        for uri in &cases {
            let baseline = base_redact_malformed_uri(uri);
            let actual = redact_malformed_uri(uri);
            for marker in markers {
                if !baseline.contains(marker) {
                    assert!(
                        !actual.contains(marker),
                        "malformed masking showed '{marker}' for {uri:?}: base={baseline:?}, actual={actual:?}"
                    );
                }
            }

            if let Err(err) = ParsedUri::parse(uri) {
                let msg = err.to_string();
                for marker in markers {
                    if !baseline.contains(marker) {
                        assert!(
                            !msg.contains(marker),
                            "ParsedUri::parse error showed '{marker}' for {uri:?}: {msg:?}"
                        );
                    }
                }
            }
        }
    }

    #[cfg(feature = "bolt")]
    #[test]
    fn bolt_uris_reject_unencoded_password_delimiters_without_echoing_them() {
        for raw in [
            "bolt://neo4j:S3cr3t pa@ss#w0rd@127.0.0.1:7687",
            "bolt://neo4j:Hunter2 x@yz#Q@127.0.0.1:7687",
            "bolt://neo4j:pa/ss@127.0.0.1:7687",
            "bolt://neo4j:pa?ss@127.0.0.1:7687",
        ] {
            let error = ParsedUri::parse(raw).expect_err("unencoded delimiters must be rejected");
            let message = error.to_string();
            assert!(message.contains("percent-encode"), "{message}");
            for leaked in [
                "S3cr3t", "pa@ss", "ss#w0rd", "Hunter2", "pa/ss", "pa?ss", "yz",
            ] {
                assert!(!message.contains(leaked), "{raw} leaked in {message}");
            }
        }

        // Percent-encoded delimiters and `@` in paths or queries stay valid.
        let encoded = ParsedUri::parse("bolt://neo4j:p%40ss%2Fw%3Frd%23x@127.0.0.1:7687")
            .expect("percent-encoded password");
        let Auth::Basic {
            username, password, ..
        } = &encoded.auth
        else {
            panic!("expected basic auth, got {:?}", encoded.auth);
        };
        assert_eq!(username, "neo4j");
        assert_eq!(password, "p@ss/w?rd#x");
        for raw in [
            "bolt://localhost:7687/db?contact=ops@example.com",
            "bolt://localhost:7687/db/team@prod",
        ] {
            ParsedUri::parse(raw).expect("an @ in a path or query is not a password");
        }
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn decodes_percent_encoded_userinfo_and_path_exactly_once() {
        let parsed =
            ParsedUri::parse("postgresql://user%40name:p%40ss%2Fw%3Frd%23x%25@db:5432/my%20db")
                .expect("percent-encoded userinfo and path");
        let Auth::Basic {
            username, password, ..
        } = &parsed.auth
        else {
            panic!("expected basic auth, got {:?}", parsed.auth);
        };
        assert_eq!(username, "user@name");
        assert_eq!(password, "p@ss/w?rd#x%");
        assert_eq!(parsed.database.as_deref(), Some("my db"));

        // Redaction still hides both the encoded and decoded password forms.
        let debug = format!("{parsed:?}");
        let display = format!("{parsed}");
        for rendered in [&debug, &display] {
            for secret in ["p%40ss%2Fw%3Frd%23x%25", "p@ss/w?rd#x%"] {
                assert!(!rendered.contains(secret), "{rendered}");
            }
            assert!(rendered.contains("***"), "{rendered}");
        }

        // Query values are already decoded by the URL parser and must not be decoded twice.
        let query = ParsedUri::parse("postgresql://db:5432/base?database=my%2520db")
            .expect("percent-encoded query value");
        assert_eq!(query.database.as_deref(), Some("my%20db"));
    }

    #[cfg(feature = "postgres")]
    #[test]
    fn invalid_utf8_after_percent_decoding_is_an_invalid_uri() {
        for raw in [
            "postgresql://user%FF:pw@db:5432/base",
            "postgresql://user:p%FF@db:5432/base",
            "postgresql://user:pw@db:5432/%FF",
        ] {
            let error = ParsedUri::parse(raw).expect_err("invalid UTF-8 must be rejected");
            assert_eq!(error.code(), voyager_ogm::ErrorCode::InvalidUri, "{raw}");
            assert!(error.to_string().contains("not valid UTF-8"), "{error}");
            assert!(!error.to_string().contains("\u{FFFD}"), "{error}");
        }
    }

    #[test]
    fn disabled_protocols_report_the_missing_feature() {
        assert_protocol_available("bolt://localhost:7687", DatabaseProtocol::Bolt, "bolt");
        assert_protocol_available(
            "postgresql://localhost:5432/graph",
            DatabaseProtocol::Postgres,
            "postgres",
        );
        assert_protocol_available("redis://localhost:6379", DatabaseProtocol::Redis, "redis");
    }

    #[test]
    fn inject_uri_credentials_handles_special_chars_prefixes_duckdb_and_errors() {
        let cases = [
            (
                "bolt://127.0.0.1:7687",
                Some("neo4j"),
                Some("p@ss:/?#%pw"),
                "bolt://neo4j:p%40ss%3A%2F%3F%23%25pw@127.0.0.1:7687",
            ),
            (
                "voyager:postgresql://127.0.0.1:5456/voyager_graph",
                Some("pg@user"),
                Some("sec/ret?1#2"),
                "voyager:postgresql://pg%40user:sec%2Fret%3F1%232@127.0.0.1:5456/voyager_graph",
            ),
            (
                "voyager+bridge:neo4j://127.0.0.1:7687",
                Some("alice"),
                Some("pw123"),
                "voyager+bridge:neo4j://alice:pw123@127.0.0.1:7687",
            ),
            (
                "voyager+native:bolt://127.0.0.1:7687",
                Some("bob"),
                None,
                "voyager+native:bolt://bob@127.0.0.1:7687",
            ),
            (
                "duckdb:///tmp/local.db",
                Some("ignored"),
                Some("ignored_pw"),
                "duckdb:///tmp/local.db",
            ),
            ("duckdb", Some("ignored"), Some("ignored_pw"), "duckdb"),
            (
                "bolt://existing:old@127.0.0.1:7687",
                None,
                None,
                "bolt://existing:old@127.0.0.1:7687",
            ),
        ];

        for (raw, user, pass, expected) in cases {
            let out = inject_uri_credentials(raw, user, pass).expect("valid injection");
            assert_eq!(out, expected, "raw={raw}");
        }

        // Password without username (neither in URI nor argument) must fail.
        let no_user_err = inject_uri_credentials("bolt://127.0.0.1:7687", None, Some("secret_pw"))
            .expect_err("password without username must fail");
        assert!(matches!(no_user_err, NetError::InvalidUri(_)));

        // Malformed URI must redact embedded password in error message.
        let malformed_err = inject_uri_credentials(
            "bolt://neo4j:SUPER_SECRET_19@bad host:7687",
            Some("alice"),
            Some("new_pw"),
        )
        .expect_err("malformed URI must fail");
        let msg = malformed_err.to_string();
        assert!(!msg.contains("SUPER_SECRET_19"), "leaked secret: {msg}");

        // Literal percent sequences round-trip through inject_uri_credentials -> ParsedUri::parse.
        for literal_pw in ["p%20w", "100%", "a%2Fb"] {
            let injected = inject_uri_credentials(
                "postgresql://127.0.0.1:5456/voyager_graph",
                Some("user%20name"),
                Some(literal_pw),
            )
            .expect("inject literal percent password");
            let parsed = ParsedUri::parse(&injected).expect("round-trip injected URI");
            assert_eq!(
                parsed.auth,
                Auth::Basic {
                    username: "user%20name".to_string(),
                    password: literal_pw.to_string(),
                    realm: None,
                },
                "literal_pw={literal_pw}, injected={injected}"
            );
        }
    }

    #[cfg(feature = "redis")]
    #[test]
    fn redis_ssl_cert_reqs_matches_resolved_tls_mode() {
        for ok_uri in [
            "redis://127.0.0.1:6379?ssl_cert_reqs=none",
            "rediss://127.0.0.1:6379?ssl_cert_reqs=required",
            "redis://127.0.0.1:6379?tls=true&ssl_cert_reqs=required",
            "redis://127.0.0.1:6379?tls=insecure&ssl_cert_reqs=none",
            "falkordbs://127.0.0.1:6379?ssl_cert_reqs=REQUIRED",
        ] {
            ParsedUri::parse(ok_uri).expect("matching ssl_cert_reqs must parse");
        }

        for (bad_uri, expected_hint) in [
            (
                "rediss://127.0.0.1:6379?ssl_cert_reqs=none",
                "redis://host?tls=insecure",
            ),
            (
                "rediss://127.0.0.1:6379?ssl_cert_reqs=optional",
                "redis://host?tls=insecure",
            ),
            ("redis://127.0.0.1:6379?ssl_cert_reqs=required", "rediss://"),
            ("redis://127.0.0.1:6379?ssl_cert_reqs=optional", "rediss://"),
            (
                "redis://127.0.0.1:6379?tls=insecure&ssl_cert_reqs=required",
                "rediss://",
            ),
            (
                "redis://127.0.0.1:6379?tls=insecure&ssl_cert_reqs=optional",
                "rediss://",
            ),
            ("rediss://127.0.0.1:6379?ssl_cert_reqs=bogus", "required"),
        ] {
            let err = ParsedUri::parse(bad_uri).expect_err("mismatched ssl_cert_reqs must fail");
            assert_eq!(err.code(), voyager_ogm::ErrorCode::InvalidUri, "{bad_uri}");
            let msg = err.to_string();
            assert!(msg.contains(expected_hint), "{bad_uri} -> {msg}");
        }
    }

    #[test]
    fn all_schemes_reject_unencoded_password_delimiters_without_echoing_fragments() {
        let schemes = [
            "bolt",
            "bolt+s",
            "bolt+ssc",
            "neo4j",
            "neo4j+s",
            "neo4j+ssc",
            "memgraph",
            "memgraph+s",
            "memgraph+ssc",
            "falkordb",
            "falkordbs",
            "redis",
            "rediss",
            "postgresql",
            "postgresql+s",
            "postgresql+ssc",
            "postgres",
            "postgres+s",
            "postgres+ssc",
            "age",
            "age+s",
            "age+ssc",
            "pg19",
        ];
        let bad_passwords = [
            ("123#abc", "%23"),
            ("123/abc", "%2F"),
            ("123?abc", "%3F"),
            ("pa/ss", "%2F"),
            ("pa?ss", "%3F"),
            ("pa#ss", "%23"),
            ("p@ss/word", "%40"),
            ("p@ss?word", "%40"),
            ("p@ss#word", "%40"),
            ("p@ss@word", "%40"),
        ];
        for scheme in schemes {
            for (password, expected_hint) in bad_passwords {
                let raw = format!("{scheme}://user:{password}@127.0.0.1:7687/voyager_graph");
                let err = ParsedUri::parse(&raw)
                    .expect_err("unencoded password delimiter must be rejected");
                assert_eq!(
                    err.code(),
                    voyager_ogm::ErrorCode::InvalidUri,
                    "{raw}: {err}"
                );
                let message = err.to_string();
                assert!(
                    message.contains("percent-encode") && message.contains(expected_hint),
                    "expected percent-encoding hint ({expected_hint}) for {raw}: {message}"
                );
                for fragment in [
                    "123", "abc", "p@ss", "/word", "?word", "#word", "@word", password,
                ] {
                    assert!(
                        !message.contains(fragment),
                        "leaked {fragment} in error for {raw}: {message}"
                    );
                }
            }
        }

        // Valid IPv6 URI with `@` in path or query is not rejected.
        for valid in [
            "bolt://[::1]:7687/db/team@prod",
            "bolt://[::1]:7687/db?contact=ops@example.com",
        ] {
            if DatabaseProtocol::Bolt.is_enabled() {
                ParsedUri::parse(valid).expect("IPv6 URI with @ in path/query must stay valid");
            }
        }
    }
}
