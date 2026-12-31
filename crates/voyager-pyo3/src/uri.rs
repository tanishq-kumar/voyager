//! Python bindings for `voyager_drivers::ParsedUri`.
//!
//! Exposes the shared Rust URI parser so Python bridges and native drivers accept
//! and interpret connection URIs identically (schemes, +s/+ssc TLS modes, query
//! parameters, IPv6 brackets, percent-encoded credentials, and database/graph
//! defaults).

use pyo3::prelude::*;
use std::collections::HashMap;
use voyager_drivers::config::{Auth, TlsMode};
use voyager_drivers::redact::redact_uri;
use voyager_drivers::tls::{SslMode, SslNegotiation, TlsOptions};
use voyager_drivers::uri::{DatabaseProtocol, ParsedUri, UriParseOutcome};

use crate::errors::net_err_to_py;

fn protocol_name(protocol: DatabaseProtocol) -> &'static str {
    match protocol {
        DatabaseProtocol::Bolt => "bolt",
        DatabaseProtocol::Postgres => "postgres",
        DatabaseProtocol::Redis => "redis",
        DatabaseProtocol::DuckDb => "duckdb",
        DatabaseProtocol::Relate => "relate",
        DatabaseProtocol::Mock => "mock",
        other => {
            unreachable!("unhandled DatabaseProtocol variant in voyager-pyo3: {other:?}")
        }
    }
}

fn tls_mode_name(mode: TlsMode) -> &'static str {
    match mode {
        TlsMode::Disabled => "disabled",
        TlsMode::Required => "required",
        TlsMode::SelfSigned => "self_signed",
        other => {
            unreachable!("unhandled TlsMode variant in voyager-pyo3: {other:?}")
        }
    }
}

/// Structured, validated connection URI parsed by the native Rust driver layer.
#[pyclass(
    name = "ParsedUri",
    module = "voyager_ogm._voyager_rs",
    frozen,
    eq,
    from_py_object
)]
#[derive(Clone, PartialEq, Eq)]
pub struct PyParsedUri {
    inner: ParsedUri,
}

impl PyParsedUri {
    /// Wraps an already-parsed Rust `ParsedUri`.
    pub(crate) fn from_inner(inner: ParsedUri) -> Self {
        Self { inner }
    }
}

#[pymethods]
impl PyParsedUri {
    /// Parses a connection URI string into a validated `ParsedUri`.
    #[new]
    #[pyo3(signature = (raw_uri))]
    fn new(raw_uri: &str) -> PyResult<Self> {
        Self::parse(raw_uri)
    }

    /// Parses a connection URI string into a validated `ParsedUri`.
    #[staticmethod]
    #[pyo3(signature = (raw_uri))]
    pub fn parse(raw_uri: &str) -> PyResult<Self> {
        ParsedUri::parse(raw_uri)
            .map(Self::from_inner)
            .map_err(net_err_to_py)
    }

    /// Parses a connection URI string and returns `(parsed, reason, bad_scheme)` so
    /// callers can distinguish missing or unsupported schemes without inspecting error text.
    #[staticmethod]
    #[pyo3(signature = (raw_uri))]
    pub fn parse_or_classify(
        raw_uri: &str,
    ) -> PyResult<(Option<Self>, Option<&'static str>, Option<String>)> {
        match ParsedUri::parse_outcome(raw_uri).map_err(net_err_to_py)? {
            UriParseOutcome::Parsed(parsed) => Ok((Some(Self::from_inner(*parsed)), None, None)),
            UriParseOutcome::MissingScheme => Ok((None, Some("missing_scheme"), None)),
            UriParseOutcome::UnsupportedScheme(scheme) => {
                Ok((None, Some("unsupported_scheme"), Some(scheme)))
            }
            other => {
                unreachable!("unhandled UriParseOutcome variant in voyager-pyo3: {other:?}")
            }
        }
    }

    /// Resolved protocol identifier (`"bolt"`, `"postgres"`, `"redis"`, `"duckdb"`, `"relate"`, or `"mock"`).
    #[getter]
    fn protocol(&self) -> &'static str {
        protocol_name(self.inner.protocol)
    }

    /// Normalized lowercase URI scheme after stripping any Voyager namespace prefix.
    #[getter]
    fn scheme(&self) -> String {
        self.inner.scheme()
    }

    /// Hostname or IP address (IPv6 addresses retain brackets, e.g. `"[::1]"`).
    #[getter]
    fn host(&self) -> &str {
        &self.inner.host
    }

    /// Resolved TCP port, if applicable for the protocol.
    #[getter]
    fn port(&self) -> Option<u16> {
        self.inner.port
    }

    /// Decoded username embedded in the URI authority, when present and non-empty.
    #[getter]
    fn username(&self) -> Option<&str> {
        match &self.inner.auth {
            Auth::Basic { username, .. } if !username.is_empty() => Some(username.as_str()),
            _ => None,
        }
    }

    /// Decoded password or bearer token embedded in the URI authority, when present and non-empty.
    #[getter]
    fn password(&self) -> Option<&str> {
        match &self.inner.auth {
            Auth::Basic { password, .. } if !password.is_empty() => Some(password.as_str()),
            Auth::Bearer { token } if !token.is_empty() => Some(token.as_str()),
            _ => None,
        }
    }

    /// Target database catalog, file path, or Redis/FalkorDB graph name.
    #[getter]
    fn database(&self) -> Option<&str> {
        self.inner.database.as_deref()
    }

    /// Resolved graph name (`?graph=` / `?graph_name=`, or `database` on Redis/FalkorDB).
    #[getter]
    fn graph_name(&self) -> Option<&str> {
        self.inner.graph_name()
    }

    /// Resolved Redis logical database index (`?db=N` or all-digit `/N` path), if applicable.
    #[getter]
    fn logical_database(&self) -> Option<u32> {
        self.inner.logical_database()
    }

    /// Resolved coarse TLS mode (`"disabled"`, `"required"`, or `"self_signed"`).
    #[getter]
    fn tls(&self) -> &'static str {
        tls_mode_name(self.inner.tls)
    }

    /// Effective libpq `sslmode` (`"disable"`, `"allow"`, `"prefer"`, `"require"`, `"verify-ca"`, or `"verify-full"`).
    #[getter]
    fn sslmode(&self) -> PyResult<&'static str> {
        SslMode::from_uri(&self.inner)
            .map(SslMode::as_str)
            .map_err(net_err_to_py)
    }

    /// Effective PostgreSQL `sslnegotiation` mode (`"postgres"` or `"direct"`).
    #[getter]
    fn sslnegotiation(&self) -> PyResult<&'static str> {
        let mode = SslMode::from_uri(&self.inner).map_err(net_err_to_py)?;
        let negotiation = SslNegotiation::from_uri(&self.inner, mode).map_err(net_err_to_py)?;
        Ok(match negotiation {
            SslNegotiation::Postgres => "postgres",
            SslNegotiation::Direct => "direct",
        })
    }

    /// Trusted CA PEM bundle path (`?tls_ca_file=` or `?sslrootcert=`), excluding `"system"`.
    #[getter]
    fn ca_file(&self) -> Option<String> {
        TlsOptions::from_params(&self.inner.params)
            .ca_file
            .map(|path| path.to_string_lossy().into_owned())
    }

    /// Client certificate PEM path (`?tls_cert_file=` or `?sslcert=`).
    #[getter]
    fn client_cert_file(&self) -> Option<String> {
        TlsOptions::from_params(&self.inner.params)
            .client_cert_file
            .map(|path| path.to_string_lossy().into_owned())
    }

    /// Client private key PEM path (`?tls_key_file=` or `?sslkey=`).
    #[getter]
    fn client_key_file(&self) -> Option<String> {
        TlsOptions::from_params(&self.inner.params)
            .client_key_file
            .map(|path| path.to_string_lossy().into_owned())
    }

    /// Override SNI / certificate hostname (`?tls_server_name=`).
    #[getter]
    fn server_name(&self) -> Option<&str> {
        self.inner
            .params
            .get("tls_server_name")
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }

    /// Copy of parsed URI query parameters.
    #[getter]
    fn params(&self) -> HashMap<String, String> {
        self.inner.params.clone()
    }

    /// Optional backend hint from namespace prefix (for example `"native"` or `"bridge"`).
    #[getter]
    fn backend_hint(&self) -> Option<&str> {
        self.inner.backend_hint.as_deref()
    }

    /// Original trimmed connection URI string.
    #[getter]
    fn raw(&self) -> &str {
        &self.inner.raw
    }

    /// Socket address formatted as `host:port` (bracketing IPv6 hosts).
    fn socket_addr(&self) -> String {
        self.inner.socket_addr()
    }

    /// Whether the URI explicitly selects FalkorDB (`falkordb://`, `falkordbs://`, or `falkor://`).
    fn targets_falkordb(&self) -> bool {
        self.inner.targets_falkordb()
    }

    /// Whether a PostgreSQL URI explicitly targets Apache AGE (`age*://`, `?age`, or `?dialect=age`).
    fn uses_age(&self) -> bool {
        self.inner.uses_age()
    }

    fn __str__(&self) -> String {
        self.inner.to_string()
    }

    fn __repr__(&self) -> String {
        format!("ParsedUri({:?})", redact_uri(&self.inner.raw))
    }
}
