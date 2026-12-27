//! Configuration options for connection pools, TLS, authentication, and database engines.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::Duration;

use crate::redact::{Secret, redact_uri};
use crate::tls::TlsOptions;
use crate::uri::ParsedUri;

/// Authentication schemes supported by database wire protocols.
///
/// `Debug` never prints a password or token: a configured secret appears as
/// `"***"` and an empty one as `None`. Serialisation is not redacted, because a
/// serialised configuration is expected to round-trip; treat `Serialize` output
/// of this type (and of [`ConnectionConfig`]) as secret material and never log it.
#[derive(Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub enum Auth {
    /// No authentication credentials.
    #[default]
    None,
    /// Standard username and password authentication with optional realm/database.
    Basic {
        /// Username identifier.
        username: String,
        /// Password secret.
        password: String,
        /// Optional authentication realm (e.g. for Neo4j multi-realm setups).
        realm: Option<String>,
    },
    /// Bearer token / JWT authentication.
    Bearer {
        /// Secret token string.
        token: String,
    },
}

impl fmt::Debug for Auth {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => f.write_str("None"),
            Self::Basic {
                username,
                password,
                realm,
            } => f
                .debug_struct("Basic")
                .field("username", username)
                .field("password", &Secret(password))
                .field("realm", realm)
                .finish(),
            Self::Bearer { token } => f
                .debug_struct("Bearer")
                .field("token", &Secret(token))
                .finish(),
        }
    }
}

/// Transport Layer Security (TLS) configuration modes.
///
/// PostgreSQL refines this with [`SslMode`](crate::tls::SslMode) (`?sslmode=`), which follows libpq.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub enum TlsMode {
    /// Plaintext TCP connection without TLS encryption.
    #[default]
    Disabled,
    /// TLS with the server certificate verified against the trusted roots (the system store, or
    /// [`TlsOptions::ca_file`]) and the hostname (`bolt+s`, `neo4j+s`, `rediss`, `postgresql+s`).
    Required,
    /// TLS that accepts any server certificate (`bolt+ssc`, `neo4j+ssc`, `?tls=insecure`): the
    /// traffic is encrypted but the server is not authenticated. For development only.
    SelfSigned,
}

/// Asynchronous connection pool configuration parameters.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PoolConfig {
    /// Minimum number of idle connections maintained in the pool. Default is 1.
    pub min_idle: usize,
    /// Maximum number of active and idle connections allowed in the pool. Default is 10.
    pub max_size: usize,
    /// Maximum time to wait when acquiring a connection before returning a `PoolExhausted` error. Default is 30s.
    pub acquire_timeout: Duration,
    /// Maximum time a connection can remain idle in the pool before being evicted. Default is 10 minutes.
    pub idle_timeout: Option<Duration>,
    /// Maximum total lifetime of a connection from creation to retirement. Default is 30 minutes.
    pub max_lifetime: Option<Duration>,
    /// Interval between background health-check and idle-eviction sweeps. Default is 30 seconds.
    pub health_check_interval: Duration,
    /// Whether to perform a liveness probe (ping/RESET) on every connection acquisition. Default is false.
    pub test_on_acquire: bool,
    /// Maximum idle duration before a liveness probe (ping/RESET) is run on acquire.
    ///
    /// When `Some(threshold)`, connections idle for longer than `threshold` are pinged before
    /// reuse; connections reused within `threshold` skip the extra round-trip. Default is 30s.
    #[serde(default = "default_test_on_idle_after")]
    pub test_on_idle_after: Option<Duration>,
}

const fn default_test_on_idle_after() -> Option<Duration> {
    Some(Duration::from_secs(30))
}

impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            min_idle: 1,
            max_size: 10,
            acquire_timeout: Duration::from_secs(30),
            idle_timeout: Some(Duration::from_secs(600)),
            max_lifetime: Some(Duration::from_secs(1800)),
            health_check_interval: Duration::from_secs(30),
            test_on_acquire: false,
            test_on_idle_after: default_test_on_idle_after(),
        }
    }
}

impl PoolConfig {
    /// Creates a new `PoolConfig` with default settings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the maximum connection pool capacity.
    pub fn with_max_size(mut self, size: usize) -> Self {
        self.max_size = size;
        self
    }

    /// Sets the minimum number of idle connections.
    pub fn with_min_idle(mut self, min: usize) -> Self {
        self.min_idle = min;
        self
    }

    /// Sets the connection acquisition timeout.
    pub fn with_acquire_timeout(mut self, timeout: Duration) -> Self {
        self.acquire_timeout = timeout;
        self
    }

    /// Sets the idle connection eviction timeout.
    pub fn with_idle_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.idle_timeout = timeout;
        self
    }

    /// Sets the maximum connection lifetime before recycling.
    pub fn with_max_lifetime(mut self, lifetime: Option<Duration>) -> Self {
        self.max_lifetime = lifetime;
        self
    }

    /// Sets whether to perform a liveness probe on every connection acquisition.
    pub fn with_test_on_acquire(mut self, test: bool) -> Self {
        self.test_on_acquire = test;
        self
    }

    /// Sets the idle duration threshold after which a liveness probe is sent on acquire.
    pub fn with_test_on_idle_after(mut self, threshold: Option<Duration>) -> Self {
        self.test_on_idle_after = threshold;
        self
    }

    /// Sets the interval between background health-check and idle-eviction sweeps.
    pub fn with_health_check_interval(mut self, interval: Duration) -> Self {
        self.health_check_interval = interval;
        self
    }
}

/// Comprehensive connection options for an engine instance.
///
/// `Debug` never prints a password or token: the URI's userinfo and the
/// credentials in [`Auth`] are redacted. Serialisation is not redacted, because
/// a serialised configuration is expected to round-trip; a serialised
/// `ConnectionConfig` contains the password in clear text, so treat it as secret
/// material and never log it.
#[derive(Clone, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConnectionConfig {
    /// Target connection URI (e.g. `bolt://localhost:7687` or `postgresql://localhost:5455/postgres`).
    pub uri: String,
    /// Authentication credentials.
    pub auth: Auth,
    /// Target database catalog or graph name.
    pub database: Option<String>,
    /// Transport security mode.
    pub tls: TlsMode,
    /// TLS settings (CA bundle, client certificate, server name). Fields set here win over the
    /// matching URI parameters.
    #[serde(default)]
    pub tls_options: TlsOptions,
    /// Physical TCP socket connection timeout. Default is 10s.
    pub connect_timeout: Duration,
    /// Maximum execution timeout for any single query on the wire. Default is 30s.
    pub query_timeout: Option<Duration>,
    /// Asynchronous connection pool settings.
    pub pool: PoolConfig,
    /// Open connections with wire-level read-only access mode enforced.
    #[serde(default)]
    pub read_only: bool,
}

impl fmt::Debug for ConnectionConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectionConfig")
            .field("uri", &redact_uri(&self.uri))
            .field("auth", &self.auth)
            .field("database", &self.database)
            .field("tls", &self.tls)
            .field("connect_timeout", &self.connect_timeout)
            .field("query_timeout", &self.query_timeout)
            .field("pool", &self.pool)
            .field("read_only", &self.read_only)
            .finish()
    }
}

impl Default for ConnectionConfig {
    fn default() -> Self {
        Self {
            uri: "bolt://localhost:7687".to_string(),
            auth: Auth::None,
            database: None,
            tls: TlsMode::Disabled,
            tls_options: TlsOptions::default(),
            connect_timeout: Duration::from_secs(10),
            query_timeout: Some(Duration::from_secs(30)),
            pool: PoolConfig::default(),
            read_only: false,
        }
    }
}

impl ConnectionConfig {
    /// Parses `uri` and creates a connection config, returning an error if the URI is malformed.
    pub fn try_from_uri(uri: impl Into<String>) -> crate::error::Result<Self> {
        let uri_str = uri.into();
        let parsed = ParsedUri::parse(&uri_str)?;
        let mut config = Self {
            uri: uri_str,
            auth: parsed.auth,
            database: parsed.database,
            tls: parsed.tls,
            tls_options: TlsOptions::from_params(&parsed.params),
            ..Default::default()
        };
        if let Some(t) = parsed
            .params
            .get("connect_timeout")
            .and_then(|s| s.parse::<u64>().ok())
        {
            config.connect_timeout = Duration::from_secs(t);
        }
        if let Some(t) = parsed
            .params
            .get("query_timeout")
            .and_then(|s| s.parse::<u64>().ok())
        {
            config.query_timeout = Some(Duration::from_secs(t));
        }
        Ok(config)
    }

    /// Creates a connection config from a URI string, falling back to defaults on invalid URIs.
    ///
    /// Prefer [`Self::try_from_uri`] so malformed URIs fail loudly instead of silently using defaults.
    #[deprecated(
        since = "0.6.0",
        note = "use ConnectionConfig::try_from_uri instead so malformed URIs return an error"
    )]
    pub fn from_uri(uri: impl Into<String>) -> Self {
        let uri_str = uri.into();
        Self::try_from_uri(uri_str.clone()).unwrap_or_else(|_| Self {
            uri: uri_str,
            ..Default::default()
        })
    }

    /// Sets the physical TCP socket connection timeout.
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// Sets basic username and password authentication.
    pub fn with_auth(mut self, username: impl Into<String>, password: impl Into<String>) -> Self {
        self.auth = Auth::Basic {
            username: username.into(),
            password: password.into(),
            realm: None,
        };
        self
    }

    /// Sets the target database or graph name.
    pub fn with_database(mut self, database: impl Into<String>) -> Self {
        self.database = Some(database.into());
        self
    }

    /// Sets wire-level read-only access enforcement for connections using this config.
    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }

    /// Sets the TLS mode. A TLS mode requested by the URI scheme is never downgraded: the
    /// connection uses TLS when either this or the URI asks for it.
    pub fn with_tls(mut self, mode: TlsMode) -> Self {
        self.tls = mode;
        self
    }

    /// Sets the TLS options (CA bundle, client certificate and key, server name override).
    pub fn with_tls_options(mut self, options: TlsOptions) -> Self {
        self.tls_options = options;
        self
    }

    /// Sets the query execution timeout.
    pub fn with_query_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.query_timeout = timeout;
        self
    }

    /// Sets the pool configuration.
    pub fn with_pool(mut self, pool: PoolConfig) -> Self {
        self.pool = pool;
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A value distinctive enough that an accidental leak is unmistakable.
    const SECRET: &str = "s3cr3t-326";

    #[test]
    fn auth_basic_debug_redacts_password() {
        let auth = Auth::Basic {
            username: "neo4j".to_string(),
            password: SECRET.to_string(),
            realm: Some("native".to_string()),
        };
        let rendered = format!("{auth:?}");
        assert!(!rendered.contains(SECRET), "{rendered}");
        assert!(rendered.contains("username: \"neo4j\""), "{rendered}");
        assert!(rendered.contains("password: \"***\""), "{rendered}");
        assert!(rendered.contains("realm: Some(\"native\")"), "{rendered}");
    }

    #[test]
    fn auth_bearer_debug_redacts_token() {
        let auth = Auth::Bearer {
            token: SECRET.to_string(),
        };
        let rendered = format!("{auth:?}");
        assert!(!rendered.contains(SECRET), "{rendered}");
        assert!(rendered.contains("token: \"***\""), "{rendered}");
    }

    #[test]
    fn auth_absent_secret_debug_prints_none() {
        let empty_password = Auth::Basic {
            username: "neo4j".to_string(),
            password: String::new(),
            realm: None,
        };
        assert_eq!(
            format!("{empty_password:?}"),
            r#"Basic { username: "neo4j", password: None, realm: None }"#
        );
        assert_eq!(format!("{:?}", Auth::None), "None");
        assert_eq!(
            format!(
                "{:?}",
                Auth::Bearer {
                    token: String::new()
                }
            ),
            "Bearer { token: None }"
        );
    }

    #[cfg(feature = "bolt")]
    #[test]
    fn connection_config_debug_redacts_uri_and_auth() {
        let config =
            ConnectionConfig::try_from_uri(format!("bolt://neo4j:{SECRET}@db:7687/movies"))
                .expect("valid URI");
        let rendered = format!("{config:?}");
        assert!(!rendered.contains(SECRET), "{rendered}");
        assert!(
            rendered.contains("bolt://neo4j:***@db:7687/movies"),
            "{rendered}"
        );
        assert!(rendered.contains("password: \"***\""), "{rendered}");
        assert!(
            rendered.contains("database: Some(\"movies\")"),
            "{rendered}"
        );
    }

    #[test]
    fn connection_config_try_from_uri_rejects_malformed_uris() {
        assert!(ConnectionConfig::try_from_uri("not a valid uri").is_err());
        let cfg = ConnectionConfig::try_from_uri("bolt://localhost:7687/movies?query_timeout=5")
            .expect("valid bolt URI");
        assert_eq!(cfg.database.as_deref(), Some("movies"));
        assert_eq!(cfg.query_timeout, Some(Duration::from_secs(5)));
    }

    #[test]
    fn pool_config_defaults_and_builders() {
        let cfg = PoolConfig::default();
        assert!(!cfg.test_on_acquire);
        assert_eq!(cfg.test_on_idle_after, Some(Duration::from_secs(30)));

        let custom = PoolConfig::new()
            .with_test_on_acquire(true)
            .with_test_on_idle_after(Some(Duration::from_secs(5)));
        assert!(custom.test_on_acquire);
        assert_eq!(custom.test_on_idle_after, Some(Duration::from_secs(5)));

        let disabled = PoolConfig::new().with_test_on_idle_after(None);
        assert_eq!(disabled.test_on_idle_after, None);
    }
}
