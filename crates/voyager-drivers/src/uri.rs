//! Database connection URI parsing and protocol resolution for Voyager OGM.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use url::Url;

use crate::config::{Auth, TlsMode};
use crate::error::{NetError, Result};
use crate::redact::{RedactedParams, redact_uri, redact_userinfo};

/// Supported graph and relational wire database protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DatabaseProtocol {
    /// Neo4j / Memgraph Bolt binary wire protocol (`bolt://`, `neo4j://`).
    Bolt,
    /// PostgreSQL Frontend/Backend v3.0 wire protocol (`postgresql://`, `postgres://`).
    Postgres,
    /// Redis RESP2/RESP3 wire protocol for FalkorDB (`redis://`, `rediss://`, `falkordb://`).
    Redis,
    /// In-memory / embedded C-ABI DuckDB engine (`duckdb://`).
    DuckDb,
}

impl DatabaseProtocol {
    /// Returns the standard default TCP port for the protocol if none is specified in the URI.
    pub fn default_port(&self) -> Option<u16> {
        match self {
            Self::Bolt => Some(7687),
            Self::Postgres => Some(5432),
            Self::Redis => Some(6379),
            Self::DuckDb => None,
        }
    }

    /// Returns whether this protocol requires a network socket connection.
    pub fn is_network(&self) -> bool {
        match self {
            Self::Bolt | Self::Postgres | Self::Redis => true,
            Self::DuckDb => false,
        }
    }

    /// Returns the Cargo feature that enables this protocol, if one is required.
    pub const fn cargo_feature(&self) -> Option<&'static str> {
        match self {
            Self::Bolt => Some("bolt"),
            Self::Postgres => Some("postgres"),
            Self::Redis => Some("redis"),
            Self::DuckDb => None,
        }
    }

    /// Returns whether the current build compiled support for this protocol.
    pub const fn is_enabled(&self) -> bool {
        match self {
            Self::Bolt => cfg!(feature = "bolt"),
            Self::Postgres => cfg!(feature = "postgres"),
            Self::Redis => cfg!(feature = "redis"),
            Self::DuckDb => true,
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
        }
    }
}

/// Fully parsed and normalized connection URI descriptor.
///
/// `Debug` and `Display` never print a password or token: credentials in
/// [`ParsedUri::auth`], the userinfo of [`ParsedUri::raw`], and credential-named
/// query parameters appear as `"***"`.
#[derive(Clone, PartialEq, Eq)]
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
        let mut trimmed = raw_uri.trim();
        if trimmed.is_empty() {
            return Err(NetError::InvalidUri(
                "Connection URI cannot be empty".to_string(),
            ));
        }

        // Handle optional JDBC/SQLAlchemy-style namespace prefix
        let mut backend_hint = None;
        if let Some(rest) = trimmed.strip_prefix("voyager+native:") {
            backend_hint = Some("native".to_string());
            trimmed = rest.trim();
        } else if let Some(rest) = trimmed.strip_prefix("voyager+bridge:") {
            backend_hint = Some("bridge".to_string());
            trimmed = rest.trim();
        } else if let Some(rest) = trimmed.strip_prefix("voyager:") {
            trimmed = rest.trim();
        } else if let Some(rest) = trimmed
            .strip_prefix("vn:")
            .or_else(|| trimmed.strip_prefix("voy:"))
        {
            backend_hint = Some("native".to_string());
            trimmed = rest.trim();
        } else if let Some(rest) = trimmed.strip_prefix("voyager-drivers:") {
            backend_hint = Some("native".to_string());
            trimmed = rest.trim();
        }

        // Handle duckdb in-memory path or file path
        if trimmed.starts_with("duckdb://") || trimmed == "duckdb" {
            let path = trimmed.strip_prefix("duckdb://").unwrap_or("");
            let db_name = if path.is_empty() || path == ":memory:" {
                None
            } else {
                Some(path.to_string())
            };
            return Ok(Self {
                protocol: DatabaseProtocol::DuckDb,
                host: "localhost".to_string(),
                port: None,
                auth: Auth::None,
                database: db_name,
                tls: TlsMode::Disabled,
                params: HashMap::new(),
                backend_hint,
                raw: raw_uri.trim().to_string(),
            });
        }

        let parsed = Url::parse(trimmed).map_err(|e| {
            NetError::InvalidUri(format!(
                "Malformed URI '{}': {}",
                redact_malformed_uri(trimmed),
                e
            ))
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
            "redis" | "falkordb" | "valkey" => (DatabaseProtocol::Redis, TlsMode::Disabled),
            "rediss" | "falkordbs" | "valkeys" => (DatabaseProtocol::Redis, TlsMode::Required),
            "duckdb" => (DatabaseProtocol::DuckDb, TlsMode::Disabled),
            other => {
                return Err(NetError::InvalidUri(format!(
                    "Unsupported database URI scheme '{}'. Supported schemes: bolt://, neo4j://, memgraph://, postgresql://, age://, redis://, falkordb://, valkey://, duckdb:// (TLS: bolt+s, bolt+ssc, neo4j+s, neo4j+ssc, memgraph+s, memgraph+ssc, postgresql+s, postgresql+ssc, age+s, age+ssc, rediss, falkordbs, valkeys)",
                    other
                )));
            }
        };

        let host = parsed.host_str().unwrap_or("localhost").to_string();
        let port = parsed.port().or_else(|| protocol.default_port());

        // Extract authentication from URI userInfo
        let username = parsed.username();
        let password = parsed.password();
        let auth = if !username.is_empty() || password.is_some() {
            Auth::Basic {
                username: username.to_string(),
                password: password.unwrap_or_default().to_string(),
                realm: None,
            }
        } else {
            Auth::None
        };

        // Extract query parameters. TLS parameter names are matched case-insensitively
        // (stored lower-cased), and a TLS parameter given twice must repeat the same value.
        let mut params: HashMap<String, String> = HashMap::new();
        for (k, v) in parsed.query_pairs() {
            let lower = k.to_ascii_lowercase();
            if crate::tls::TLS_PARAMETERS.contains(&lower.as_str()) {
                if let Some(previous) = params.get(&lower)
                    && *previous != v
                {
                    return Err(NetError::InvalidUri(format!(
                        "TLS parameter '{lower}' is given more than once with different values ('{previous}' and '{v}')"
                    )));
                }
                params.insert(lower, v.into_owned());
            } else {
                params.insert(k.into_owned(), v.into_owned());
            }
        }

        // Database catalog / graph extraction
        let path = parsed.path().trim_start_matches('/');
        let mut database = if !path.is_empty() {
            Some(path.to_string())
        } else {
            None
        };

        // Override the target database if ?database= is present. For Redis/FalkorDB,
        // ?graph= selects the graph database and therefore also sets `database`.
        // For PostgreSQL/AGE, ?graph= / ?graph_name= name a graph inside the connected
        // catalog (either a SQL/PGQ property graph or an Apache AGE graph); they must
        // not replace the database sent in the startup message. They stay available in
        // `params` for introspection and graph selection.
        if let Some(db_param) = params.get("database")
            && !db_param.is_empty()
        {
            database = Some(db_param.clone());
        } else if protocol == DatabaseProtocol::Redis
            && let Some(graph_param) = params.get("graph").or_else(|| params.get("graph_name"))
            && !graph_param.is_empty()
        {
            database = Some(graph_param.clone());
        }

        // Resolve the TLS mode from the scheme and the TLS parameters (?ssl=, ?tls=,
        // ?sslmode=, ?sslrootcert=system). A parameter may strengthen a TLS scheme but never
        // weaken it, and contradictory parameters are rejected.
        let tls = crate::tls::resolve_uri_tls(&scheme, default_tls, &params)?;

        protocol.ensure_enabled()?;

        Ok(Self {
            protocol,
            host,
            port,
            auth,
            database,
            tls,
            params,
            backend_hint,
            raw: raw_uri.trim().to_string(),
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
            || self.params.contains_key("age")
            || self.params.get("dialect").map(String::as_str) == Some("age")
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

/// Redacts a URI that failed to parse. `redact_uri` masks only the password and keeps the
/// user name, but it finds the user information by the first `/`, `?` or `#`; when a password
/// contains one of those it masks nothing, so the whole user information is hidden instead.
fn redact_malformed_uri(uri: &str) -> String {
    let userinfo_redacted = redact_userinfo(uri);
    let has_split_at_before_query = uri
        .find("://")
        .map(|pos| &uri[pos + 3..])
        .map(|rest| {
            let before_query = rest.split(['?', '#']).next().unwrap_or(rest);
            let auth_end = before_query.find('/').unwrap_or(before_query.len());
            before_query[auth_end..].contains('@')
        })
        .unwrap_or(false);

    if userinfo_redacted == uri || has_split_at_before_query {
        redact_uri(&redact_credentials(uri))
    } else {
        redact_uri(&userinfo_redacted)
    }
}

/// Replaces the user information (user name and password) of a URI with `***`, so the URI
/// can appear in errors and logs. Everything between `://` and the last `@` is replaced,
/// which also covers malformed URIs whose password contains `/`, `?`, `#` or `@`.
pub fn redact_credentials(uri: &str) -> String {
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

    let mut parsed = Url::parse(rest).map_err(|e| {
        NetError::InvalidUri(format!(
            "Malformed URI '{}': {}",
            redact_malformed_uri(rest),
            e
        ))
    })?;

    if let Some(user) = username {
        parsed.set_username(user).map_err(|_| {
            NetError::InvalidUri("URI scheme does not support a username".to_string())
        })?;
    }
    if let Some(pass) = password {
        if parsed.username().is_empty() {
            return Err(NetError::InvalidUri(
                "A password requires a username in the URI or profile".to_string(),
            ));
        }
        parsed.set_password(Some(pass)).map_err(|_| {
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
        .expect_err("port is not a number");
        let slash_rendered = slash_err.to_string();
        assert!(!slash_rendered.contains(SECRET), "{slash_rendered}");
        assert!(slash_rendered.contains("token=***"), "{slash_rendered}");
    }

    #[test]
    fn redact_credentials_hides_user_information() {
        assert_eq!(
            redact_credentials("postgresql://user:SECRET@h:5432/db"),
            "postgresql://***@h:5432/db"
        );
        assert_eq!(
            redact_credentials("vn:bolt://neo4j:pa/ss@word@h:7687?x=1"),
            "vn:bolt://***@h:7687?x=1"
        );
        assert_eq!(redact_credentials("bolt://h:7687"), "bolt://h:7687");
        assert_eq!(redact_credentials("bolt:user:pw@h"), "***@h");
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
                "bolt://neo4j:p%40ss%3A%2F%3F%23%pw@127.0.0.1:7687",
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
    }
}
