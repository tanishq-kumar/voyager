//! Error types and diagnostic reporting for `voyager-ogm`.

use std::fmt;
use thiserror::Error;

/// Machine-readable diagnostic error code for Voyager OGM operations.
///
/// Every variant is registered 1:1 in `spec/diagnostics/registry.toml` and
/// verified in CI by `just diagnostics-check`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
#[cfg_attr(feature = "serde", derive(serde::Serialize, serde::Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "SCREAMING_SNAKE_CASE"))]
pub enum ErrorCode {
    /// The target dialect is unknown or does not support the requested operation.
    ///
    /// - **Cause (`engine`):** An unrecognised dialect name was passed, or the chosen dialect has
    ///   no emitter for the requested statement or DDL.
    /// - **Engines:** All.
    /// - **Fix:** Use a supported dialect name (`cypher`, `falkordb`, `age`, `iso_gql`, `sql_pgq`,
    ///   `duck_pgq`) or switch to a dialect that supports the operation.
    ///
    /// ```rust,ignore
    /// let compiled = query.compile("cypher")?;
    /// ```
    UnsupportedDialect,
    /// The target dialect does not support a query construct or function used in this query.
    ///
    /// - **Cause (`engine`):** The AST contains a feature (such as an `EXISTS` subquery on
    ///   FalkorDB or a Cypher graph-introspection function on SQL/PGQ) that cannot be represented
    ///   in the target dialect.
    /// - **Engines:** All.
    /// - **Fix:** Rewrite the query using portable constructs supported by the target dialect, or
    ///   compile for a dialect that implements the feature.
    ///
    /// ```rust,ignore
    /// // Replace unbounded hops on SQL/PGQ with an explicit upper bound:
    /// builder.hops(Some(1), Some(3));
    /// ```
    UnsupportedFeature,
    /// A node label referenced by the query or operation is not registered in the schema.
    ///
    /// - **Cause (`user`):** Schema validation checked the label against the active
    ///   `SchemaRegistry` and found no matching node definition.
    /// - **Engines:** All.
    /// - **Fix:** Register the node model with `SchemaRegistry` before validating, or fix the typo
    ///   in the label name.
    ///
    /// ```rust,ignore
    /// registry.register_node(person_schema);
    /// ```
    UnknownNodeLabel,
    /// A relationship type referenced by the query or operation is not registered in the schema.
    ///
    /// - **Cause (`user`):** Schema validation checked the relationship type against the active
    ///   `SchemaRegistry` and found no matching edge definition.
    /// - **Engines:** All.
    /// - **Fix:** Register the relationship model with `SchemaRegistry` before validating, or fix
    ///   the typo in the relationship type.
    ///
    /// ```rust,ignore
    /// registry.register_relationship(knows_schema);
    /// ```
    UnknownRelationshipType,
    /// A property value or expression does not match the declared schema type.
    ///
    /// - **Cause (`user`):** The value supplied for a node or relationship property is incompatible
    ///   with the field type declared on the model.
    /// - **Engines:** All.
    /// - **Fix:** Convert the value to the expected type or update the model field annotation.
    ///
    /// ```text
    /// Ensure integer properties receive an Int64 literal rather than a string.
    /// ```
    PropertyTypeMismatch,
    /// A query or mutation references a property that is not declared in the schema.
    ///
    /// - **Cause (`user`):** Strict schema validation rejected a property name that is absent from
    ///   the registered node or relationship model.
    /// - **Engines:** All.
    /// - **Fix:** Declare the property on the model schema or correct the property name in the
    ///   query.
    ///
    /// ```text
    /// Declare `email` on the Person node schema before projecting `p.email`.
    /// ```
    UndeclaredProperty,
    /// Source or target node labels are incompatible with the relationship's schema definition.
    ///
    /// - **Cause (`user`):** A traversal or relationship creation connects node labels that do not
    ///   match the source/target labels declared on the relationship model.
    /// - **Engines:** All.
    /// - **Fix:** Verify the traversal direction and node labels against the relationship's
    ///   declared source and target models.
    ///
    /// ```text
    /// Direction must match Knows(source=Person, target=Person).
    /// ```
    IncompatibleEndpoints,
    /// The graph topology schema document uses an unsupported format version.
    ///
    /// - **Cause (`user`):** The serialized topology JSON specifies a schema version that this
    ///   version of Voyager OGM cannot parse.
    /// - **Engines:** All.
    /// - **Fix:** Regenerate the topology document with a compatible Voyager OGM version or
    ///   upgrade Voyager OGM.
    ///
    /// ```rust,ignore
    /// let topology = extract_topology(&ast);
    /// ```
    UnsupportedTopologyVersion,
    /// A query clause has invalid syntax, ordering, or variable scoping.
    ///
    /// - **Cause (`user`):** The fluent builder or AST validator detected an invalid clause
    ///   sequence (such as adding `MATCH` after `WITH`), an unbound variable, or an invalid
    ///   identifier.
    /// - **Engines:** All.
    /// - **Fix:** Check clause ordering and ensure every referenced variable is bound in scope
    ///   before it is used.
    ///
    /// ```text
    /// Bind variables in MATCH before projecting with RETURN.
    /// ```
    InvalidClause,
    /// The Query Spec v1 JSON document failed structural or semantic validation.
    ///
    /// - **Cause (`user`):** A required field is missing, a field has the wrong type, or the
    ///   `spec_version` / `spec_revision` is unsupported.
    /// - **Engines:** All.
    /// - **Fix:** Fix the JSON document at the reported JSON Pointer according to
    ///   `spec/query_spec.v1.schema.json`.
    ///
    /// ```rust,ignore
    /// let compiled = voyager_ogm::spec::compile(&spec_json, "cypher", &opts)?;
    /// ```
    InvalidSpec,
    /// An internal AST node handle index is out of bounds in the arena.
    ///
    /// - **Cause (`voyager`):** A handle did not correspond to an allocated node in the current
    ///   `QueryAstArena`, indicating a bug or mismatched arena.
    /// - **Engines:** All.
    /// - **Fix:** Avoid mixing handles across separate `QueryBuilder` instances; if encountered
    ///   via public APIs, report a Voyager OGM bug.
    ///
    /// ```text
    /// Keep all handles within the QueryBuilder arena that created them.
    /// ```
    InvalidNodeHandle,
    /// A required AST field, clause operand, or query parameter is missing.
    ///
    /// - **Cause (`user`):** A query or mutation omitted a mandatory argument required to compile
    ///   or execute the statement.
    /// - **Engines:** All.
    /// - **Fix:** Provide the missing field or parameter named in the error message.
    ///
    /// ```text
    /// Supply all required parameters before executing the compiled query.
    /// ```
    MissingField,
    /// An internal AST structural invariant was violated during query construction or transformation.
    ///
    /// - **Cause (`voyager`):** The AST arena reached a state that should be unreachable through
    ///   valid builder operations.
    /// - **Engines:** All.
    /// - **Fix:** Report the minimal reproducing query as a Voyager OGM issue.
    ///
    /// ```text
    /// Capture `spec_export` output for the failing query when reporting an issue.
    /// ```
    AstInvariantViolation,
    /// Query emission failed while translating the AST into the target dialect.
    ///
    /// - **Cause (`voyager`):** The dialect emitter encountered an expression or clause
    ///   combination it could not render into valid target syntax.
    /// - **Engines:** All.
    /// - **Fix:** Check the error detail for the offending construct; rewrite the expression or
    ///   report a Voyager OGM emitter bug.
    ///
    /// ```rust,ignore
    /// let compiled = CypherEmitter::default().emit(&ast)?;
    /// ```
    EmissionError,
    /// A decoded wire element claimed a length larger than the available frame buffer.
    ///
    /// - **Cause (`engine`):** The server sent a truncated or malformed wire frame, triggering
    ///   Voyager's allocation-bomb guard.
    /// - **Engines:** Neo4j, Memgraph.
    /// - **Fix:** Verify server health, protocol compatibility, and network integrity; do not
    ///   bypass frame-size limits.
    ///
    /// ```text
    /// Inspect server logs for truncated Bolt wire frames.
    /// ```
    ClaimedSizeExceedsBuffer,
    /// A spatial `Point` is missing required coordinate components.
    ///
    /// - **Cause (`user`):** Constructing or decoding a `Point` requires either Cartesian `(x, y)`
    ///   or geographic `(longitude, latitude)` coordinates.
    /// - **Engines:** All.
    /// - **Fix:** Provide both `x` and `y` (or `longitude` and `latitude`) as finite numbers when
    ///   creating a `Point`.
    ///
    /// ```text
    /// Provide finite (x, y) coordinates when building a spatial Point.
    /// ```
    MissingCoordinates,
    /// Failed to establish a network connection to the database host.
    ///
    /// - **Cause (`transient`):** The target host/port was unreachable, refused the connection, or
    ///   failed DNS resolution.
    /// - **Engines:** Neo4j, Memgraph, FalkorDB, Apache AGE, PostgreSQL, Redis, Valkey.
    /// - **Fix:** Verify the database is running, the URI host and port are correct, and network
    ///   rules permit the connection.
    ///
    /// ```text
    /// Confirm the server is listening on the configured host and port.
    /// ```
    ConnectionFailed,
    /// The database rejected the supplied authentication credentials.
    ///
    /// - **Cause (`user`):** The username, password, bearer token, or auth realm was invalid or
    ///   lacked login privileges.
    /// - **Engines:** Neo4j, Memgraph, FalkorDB, Apache AGE, PostgreSQL, Redis, Valkey.
    /// - **Fix:** Verify the credentials in the URI or environment variables and confirm the
    ///   account is enabled on the database.
    ///
    /// ```text
    /// Check username, password, or auth token for the target database.
    /// ```
    AuthenticationFailed,
    /// The connection pool had no idle connections available before the acquire timeout elapsed.
    ///
    /// - **Cause (`transient`):** All pooled connections are currently in use by active queries,
    ///   transactions, or unclosed result streams.
    /// - **Engines:** Neo4j, Memgraph, FalkorDB, Apache AGE, PostgreSQL, Redis, Valkey.
    /// - **Fix:** Close active streams and transactions promptly, or increase `pool_size` /
    ///   acquire timeout.
    ///
    /// ```text
    /// Drop or close open ResultStream handles before opening new concurrent queries.
    /// ```
    PoolExhausted,
    /// A network socket or database operation timed out.
    ///
    /// - **Cause (`transient`):** The server did not respond within the configured connect, read,
    ///   or query timeout.
    /// - **Engines:** Neo4j, Memgraph, FalkorDB, Apache AGE, PostgreSQL, Redis, Valkey.
    /// - **Fix:** Check database load and query execution plans, or raise the configured timeout
    ///   for long-running queries.
    ///
    /// ```text
    /// Inspect slow queries with EXPLAIN/PROFILE before raising timeouts.
    /// ```
    Timeout,
    /// A wire protocol framing, handshake, or serialization error occurred.
    ///
    /// - **Cause (`engine`):** The database returned an unexpected wire message or incompatible
    ///   protocol version (Bolt, PostgreSQL, or RESP).
    /// - **Engines:** Neo4j, Memgraph, FalkorDB, Apache AGE, PostgreSQL, Redis, Valkey.
    /// - **Fix:** Confirm the URI scheme matches the server protocol and that the server version
    ///   is supported.
    ///
    /// ```text
    /// Match URI scheme to protocol: bolt://, postgresql://, or falkordb://.
    /// ```
    ProtocolError,
    /// TLS negotiation or certificate verification failed.
    ///
    /// - **Cause (`user`):** The server does not support TLS on that port, the local CA/client
    ///   certificate configuration is invalid, the server presented an untrusted/expired
    ///   certificate, or the scheme (`+s` vs `+ssc`) does not match the server configuration.
    /// - **Engines:** Neo4j, Memgraph, FalkorDB, Apache AGE, PostgreSQL, Redis, Valkey.
    /// - **Fix:** Use a matching scheme (`+s` for CA-verified TLS, `+ssc` for self-signed
    ///   certificates, or plain scheme for local non-TLS) and configure trusted CA certificates.
    ///
    /// ```text
    /// Use bolt+ssc:// for local self-signed TLS certificates.
    /// ```
    TlsError,
    /// The database connection, stream, or pool was closed during an operation.
    ///
    /// - **Cause (`transient`):** The client closed the session/pool or the server terminated the
    ///   TCP connection mid-operation.
    /// - **Engines:** Neo4j, Memgraph, FalkorDB, Apache AGE, PostgreSQL, Redis, Valkey.
    /// - **Fix:** Ensure operations do not run after closing the client, and retry transient
    ///   server-side disconnects.
    ///
    /// ```text
    /// Avoid reusing a client or stream after calling close().
    /// ```
    Closed,
    /// The database connection URI is malformed or uses an unrecognised scheme.
    ///
    /// - **Cause (`user`):** The URI failed parsing, omitted a required host, or contained invalid
    ///   query parameters.
    /// - **Engines:** All.
    /// - **Fix:** Provide a valid URI such as `bolt://host:7687`,
    ///   `postgresql://user:pass@host:5432/db`, `falkordb://host:6379/graph`, or `duckdb://:memory:`.
    ///
    /// ```text
    /// Example: "postgresql://postgres:postgres@127.0.0.1:5432/voyager"
    /// ```
    InvalidUri,
    /// Required connection credentials or environment variable could not be resolved.
    ///
    /// - **Cause (`user`):** A `--password-env` environment variable was unset, a password was
    ///   supplied without a username, or a PostgreSQL URI omitted a required role/username.
    /// - **Engines:** All.
    /// - **Fix:** Export the named `--password-env` variable, include a username in the URI or
    ///   pass `--username`, and provide both username and password when authenticating.
    ///
    /// ```text
    /// voyager introspect --uri postgresql://user@127.0.0.1:5432/db --password-env VOYAGER_PASSWORD
    /// ```
    MissingCredentials,
    /// The database engine reported an error while executing the statement.
    ///
    /// - **Cause (`engine`):** The server rejected the query or command due to a syntax error,
    ///   runtime error, or engine constraint.
    /// - **Engines:** All.
    /// - **Fix:** Read the database error message and inspect the compiled statement and
    ///   parameters.
    ///
    /// ```text
    /// Inspect `compiled.statement` and `compiled.parameters` to diagnose engine errors.
    /// ```
    ExecutionError,
    /// An Apache Arrow conversion, schema reconciliation, or IPC operation failed.
    ///
    /// - **Cause (`voyager`):** Building or exporting a `RecordBatch` failed due to incompatible
    ///   column types, schema drift across chunks, or Arrow IPC errors.
    /// - **Engines:** All.
    /// - **Fix:** Ensure streamed result chunks have consistent column types, or report a Voyager
    ///   OGM Arrow conversion bug.
    ///
    /// ```text
    /// Verify streamed chunks share compatible column schemas.
    /// ```
    ArrowError,
    /// A transaction lifecycle, savepoint, commit, or rollback operation failed.
    ///
    /// - **Cause (`user`):** An operation was attempted on an already committed, rolled-back, or
    ///   failed transaction, or while a transaction stream was still open.
    /// - **Engines:** All.
    /// - **Fix:** Close any open transaction streams before running another statement or
    ///   committing, and avoid reusing finished transactions.
    ///
    /// ```text
    /// Commit or roll back each transaction exactly once.
    /// ```
    TransactionError,
    /// A schema validation, DDL execution, or constraint operation failed.
    ///
    /// - **Cause (`user`):** A schema registry operation failed, or the target database rejected
    ///   one or more DDL constraints (such as Enterprise-only constraints on Neo4j Community).
    /// - **Engines:** All.
    /// - **Fix:** Inspect the error message (and `.skipped` on Neo4j Community constraint errors)
    ///   and adjust the schema definitions or target edition.
    ///
    /// ```text
    /// Review skipped constraints or schema validation diagnostics.
    /// ```
    SchemaError,
    /// An underlying operating system or network socket I/O error occurred.
    ///
    /// - **Cause (`transient`):** Reading from or writing to a network socket or stream failed at
    ///   the OS level.
    /// - **Engines:** All.
    /// - **Fix:** Check network connectivity, server health, and stream state before retrying.
    ///
    /// ```text
    /// Retry transient socket or stream I/O errors after verifying host reachability.
    /// ```
    IoError,
    /// A local input file path does not exist or cannot be read.
    ///
    /// - **Cause (`user`):** The specified file path is missing, points to a directory, or lacks
    ///   read permissions.
    /// - **Engines:** All.
    /// - **Fix:** Verify the file path exists, is a readable regular file, or pass `-` to read
    ///   from stdin.
    ///
    /// ```text
    /// voyager compile spec.json --dialect cypher
    /// ```
    InvalidPath,
    /// An unexpected internal runtime error occurred in Voyager OGM.
    ///
    /// - **Cause (`voyager`):** An internal invariant or runtime component failed outside normal
    ///   user or database error paths.
    /// - **Engines:** All.
    /// - **Fix:** Report the full traceback and minimal reproduction as a Voyager OGM issue.
    ///
    /// ```text
    /// Include `voyager_ogm::VERSION` and a minimal reproduction in bug reports.
    /// ```
    InternalError,
    /// A Python input value or query specification exceeded the maximum recursion depth.
    ///
    /// - **Cause (`user`):** The input contained a self-referencing list/dict cycle or nested
    ///   containers deeper than the conversion depth limit.
    /// - **Engines:** All.
    /// - **Fix:** Remove circular references and keep container nesting within the supported
    ///   depth limit.
    ///
    /// ```text
    /// Pass acyclic, bounded-depth values to parameters, literals, and query specs.
    /// ```
    RecursionDepthExceeded,
    /// A native client, transaction, or stream handle was used in a forked child process.
    ///
    /// - **Cause (`user`):** Unix `os.fork()` duplicates process memory without the parent's
    ///   Tokio reactor threads, so inherited handles cannot safely execute I/O.
    /// - **Engines:** Neo4j, Memgraph, FalkorDB, Apache AGE, PostgreSQL, Redis, Valkey.
    /// - **Fix:** Create a fresh `Session` or `NativeClient` inside the child process after
    ///   `os.fork()`.
    ///
    /// ```text
    /// Instantiate a new Session/NativeClient in each forked worker process.
    /// ```
    ForkedProcessHandle,
    /// An in-flight query or result stream was cancelled before completion.
    ///
    /// - **Cause (`user`):** The caller triggered `cancel()` on a session, transaction,
    ///   stream, or `CancelHandle` while execution or streaming was active.
    /// - **Engines:** Neo4j, Memgraph, FalkorDB, Apache AGE, PostgreSQL.
    /// - **Fix:** Catch cancellation errors if cancellations are expected during shutdown or
    ///   timeout, or let the query finish without cancelling.
    ///
    /// ```text
    /// stream.cancel() aborted the active query; reconnect or issue a new query on the session.
    /// ```
    Cancelled,
    /// An execution option was requested on an engine or bridge that does not support it.
    ///
    /// - **Cause (`user`):** A caller passed an option (such as `bookmarks` on a non-Neo4j
    ///   engine or a mismatched `database` override) that the target backend cannot honor.
    /// - **Engines:** All.
    /// - **Fix:** Omit the unsupported option for this engine or use an engine that supports it.
    ///
    /// ```text
    /// Remove unsupported ExecuteOptions fields (such as bookmarks) when targeting this engine.
    /// ```
    UnsupportedOption,
}

impl ErrorCode {
    /// Every registered [`ErrorCode`] variant in declaration order.
    pub const ALL: &'static [ErrorCode] = &[
        Self::UnsupportedDialect,
        Self::UnsupportedFeature,
        Self::UnknownNodeLabel,
        Self::UnknownRelationshipType,
        Self::PropertyTypeMismatch,
        Self::UndeclaredProperty,
        Self::IncompatibleEndpoints,
        Self::UnsupportedTopologyVersion,
        Self::InvalidClause,
        Self::InvalidSpec,
        Self::InvalidNodeHandle,
        Self::MissingField,
        Self::AstInvariantViolation,
        Self::EmissionError,
        Self::ClaimedSizeExceedsBuffer,
        Self::MissingCoordinates,
        Self::ConnectionFailed,
        Self::AuthenticationFailed,
        Self::PoolExhausted,
        Self::Timeout,
        Self::ProtocolError,
        Self::TlsError,
        Self::Closed,
        Self::InvalidUri,
        Self::MissingCredentials,
        Self::ExecutionError,
        Self::ArrowError,
        Self::TransactionError,
        Self::SchemaError,
        Self::IoError,
        Self::InvalidPath,
        Self::InternalError,
        Self::RecursionDepthExceeded,
        Self::ForkedProcessHandle,
        Self::Cancelled,
        Self::UnsupportedOption,
    ];

    /// Parses a symbolic `SCREAMING_SNAKE_CASE` diagnostic code into an [`ErrorCode`].
    pub fn from_str_code(code: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|variant| variant.as_str() == code)
    }

    /// Returns the static screaming-snake-case representation of this error code.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::UnsupportedDialect => "UNSUPPORTED_DIALECT",
            Self::UnsupportedFeature => "UNSUPPORTED_FEATURE",
            Self::UnknownNodeLabel => "UNKNOWN_NODE_LABEL",
            Self::UnknownRelationshipType => "UNKNOWN_RELATIONSHIP_TYPE",
            Self::PropertyTypeMismatch => "PROPERTY_TYPE_MISMATCH",
            Self::UndeclaredProperty => "UNDECLARED_PROPERTY",
            Self::IncompatibleEndpoints => "INCOMPATIBLE_ENDPOINTS",
            Self::UnsupportedTopologyVersion => "UNSUPPORTED_TOPOLOGY_VERSION",
            Self::InvalidClause => "INVALID_CLAUSE",
            Self::InvalidSpec => "INVALID_SPEC",
            Self::InvalidNodeHandle => "INVALID_NODE_HANDLE",
            Self::MissingField => "MISSING_FIELD",
            Self::AstInvariantViolation => "AST_INVARIANT_VIOLATION",
            Self::EmissionError => "EMISSION_ERROR",
            Self::ClaimedSizeExceedsBuffer => "CLAIMED_SIZE_EXCEEDS_BUFFER",
            Self::MissingCoordinates => "MISSING_COORDINATES",
            Self::ConnectionFailed => "CONNECTION_FAILED",
            Self::AuthenticationFailed => "AUTHENTICATION_FAILED",
            Self::PoolExhausted => "POOL_EXHAUSTED",
            Self::Timeout => "TIMEOUT",
            Self::ProtocolError => "PROTOCOL_ERROR",
            Self::TlsError => "TLS_ERROR",
            Self::Closed => "CLOSED",
            Self::InvalidUri => "INVALID_URI",
            Self::MissingCredentials => "MISSING_CREDENTIALS",
            Self::ExecutionError => "EXECUTION_ERROR",
            Self::ArrowError => "ARROW_ERROR",
            Self::TransactionError => "TRANSACTION_ERROR",
            Self::SchemaError => "SCHEMA_ERROR",
            Self::IoError => "IO_ERROR",
            Self::InvalidPath => "INVALID_PATH",
            Self::InternalError => "INTERNAL_ERROR",
            Self::RecursionDepthExceeded => "RECURSION_DEPTH_EXCEEDED",
            Self::ForkedProcessHandle => "FORKED_PROCESS_HANDLE",
            Self::Cancelled => "CANCELLED",
            Self::UnsupportedOption => "UNSUPPORTED_OPTION",
        }
    }

    /// Returns `true` if this error represents a semantic, syntax, or configuration issue that should not trip circuit breakers.
    ///
    /// Note: In the context of the circuit router and driver dispatch, "semantic" designates
    /// deterministic, non-transient failures (e.g. malformed queries, invalid URIs, schema/type
    /// mismatches, or malicious/corrupt wire framing like `ClaimedSizeExceedsBuffer`) that must
    /// fail loudly and immediately without tripping the circuit breaker or hammering retry loops.
    pub fn is_semantic(&self) -> bool {
        matches!(
            self,
            Self::UnsupportedDialect
                | Self::UnsupportedFeature
                | Self::UnknownNodeLabel
                | Self::UnknownRelationshipType
                | Self::PropertyTypeMismatch
                | Self::UndeclaredProperty
                | Self::IncompatibleEndpoints
                | Self::UnsupportedTopologyVersion
                | Self::InvalidClause
                | Self::InvalidSpec
                | Self::InvalidNodeHandle
                | Self::MissingField
                | Self::AstInvariantViolation
                | Self::EmissionError
                | Self::ClaimedSizeExceedsBuffer
                | Self::MissingCoordinates
                | Self::InvalidUri
                | Self::MissingCredentials
                | Self::SchemaError
                | Self::InvalidPath
                | Self::RecursionDepthExceeded
                | Self::ForkedProcessHandle
                | Self::Cancelled
                | Self::UnsupportedOption
        )
    }

    /// Returns `true` if this error represents a transient network, timeout, or pool error.
    pub fn is_transient(&self) -> bool {
        !self.is_semantic()
    }

    /// Returns the diagnostic cause classification (`"user"`, `"engine"`, `"voyager"`, or
    /// `"transient"`) matching `spec/diagnostics/registry.toml`.
    pub fn cause_kind(&self) -> &'static str {
        match self {
            Self::UnsupportedDialect
            | Self::UnsupportedFeature
            | Self::ClaimedSizeExceedsBuffer
            | Self::ProtocolError
            | Self::ExecutionError => "engine",
            Self::InvalidNodeHandle
            | Self::AstInvariantViolation
            | Self::EmissionError
            | Self::ArrowError
            | Self::InternalError => "voyager",
            Self::ConnectionFailed
            | Self::PoolExhausted
            | Self::Timeout
            | Self::Closed
            | Self::IoError => "transient",
            Self::UnknownNodeLabel
            | Self::UnknownRelationshipType
            | Self::PropertyTypeMismatch
            | Self::UndeclaredProperty
            | Self::IncompatibleEndpoints
            | Self::UnsupportedTopologyVersion
            | Self::InvalidClause
            | Self::InvalidSpec
            | Self::MissingField
            | Self::MissingCoordinates
            | Self::AuthenticationFailed
            | Self::TlsError
            | Self::InvalidUri
            | Self::MissingCredentials
            | Self::TransactionError
            | Self::SchemaError
            | Self::InvalidPath
            | Self::RecursionDepthExceeded
            | Self::ForkedProcessHandle
            | Self::Cancelled
            | Self::UnsupportedOption => "user",
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Result alias for Voyager OGM core operations.
pub type Result<T> = std::result::Result<T, Error>;

/// Formats [`Error::UnsupportedDialect`] without prepending `"<dialect> does not support "`
/// when the message already explains an unknown query dialect.
fn format_unsupported_dialect(dialect: &str, feature: &str) -> String {
    if feature.starts_with("Unsupported query dialect:") {
        feature.to_string()
    } else {
        format!("{dialect} does not support {feature}")
    }
}

/// Primary error enum for AST construction, validation, and dialect emission.
#[derive(Debug, Error)]
pub enum Error {
    /// Invalid AST node handle index in the arena.
    #[error("Invalid AST node handle index: {0}")]
    InvalidNodeHandle(u32),

    /// Missing required AST field or child node.
    #[error("Missing required AST field: {0}")]
    MissingField(String),

    /// Unsupported dialect feature or capability.
    #[error("Dialect '{dialect}' does not support feature: {feature}")]
    UnsupportedFeature {
        /// Target dialect name (e.g. "cypher", "sql_pgq", "iso_gql")
        dialect: String,
        /// Description of the unsupported feature
        feature: String,
    },

    /// Unsupported dialect or capability.
    #[error("{}", format_unsupported_dialect(dialect, feature))]
    UnsupportedDialect {
        /// Target dialect name (e.g. "Apache AGE", "FalkorDB")
        dialect: String,
        /// Description of the unsupported feature or operation
        feature: String,
    },

    /// AST structural invariant violation or malformed graph pattern.
    #[error("AST invariant violation: {0}")]
    AstInvariantViolation(String),

    /// Query emission or translation error.
    #[error("Query emission error: {0}")]
    EmissionError(String),

    /// Arrow conversion or IPC error.
    #[error("Arrow bridge error: {0}")]
    ArrowError(String),

    /// Transaction lifecycle or rollback error.
    #[error("Transaction error: {0}")]
    TransactionError(String),

    /// Schema validation or registry error.
    #[error("Schema error: {0}")]
    SchemaError(String),

    /// Invalid query specification dictionary or protocol structure.
    #[error("Invalid query specification: {0}")]
    InvalidSpec(String),

    /// Invalid query clause structure or unsupported operation.
    #[error("Invalid query clause: {0}")]
    InvalidClause(String),

    /// Missing spatial coordinates for point construction.
    #[error("Missing coordinates: {0}")]
    MissingCoordinates(String),

    /// Claimed element size exceeds available buffer capacity.
    #[error("Claimed size exceeds buffer: {0}")]
    ClaimedSizeExceedsBuffer(String),

    /// Unknown or unregistered node label in schema.
    #[error("Unknown node label: {0}")]
    UnknownNodeLabel(String),

    /// Unknown or unregistered relationship type in schema.
    #[error("Unknown relationship type: {0}")]
    UnknownRelationshipType(String),

    /// Property value does not match expected field type.
    #[error("Property type mismatch: {0}")]
    PropertyTypeMismatch(String),

    /// I/O or serialization error.
    #[error("I/O error: {0}")]
    IoError(#[from] std::io::Error),
}

impl Error {
    /// Returns the machine-readable error code associated with this error.
    pub fn code(&self) -> ErrorCode {
        match self {
            Self::InvalidNodeHandle(_) => ErrorCode::InvalidNodeHandle,
            Self::MissingField(_) => ErrorCode::MissingField,
            Self::UnsupportedFeature { .. } => ErrorCode::UnsupportedFeature,
            Self::UnsupportedDialect { .. } => ErrorCode::UnsupportedDialect,
            Self::AstInvariantViolation(_) => ErrorCode::AstInvariantViolation,
            Self::EmissionError(_) => ErrorCode::EmissionError,
            Self::ArrowError(_) => ErrorCode::ArrowError,
            Self::TransactionError(_) => ErrorCode::TransactionError,
            Self::SchemaError(_) => ErrorCode::SchemaError,
            Self::InvalidSpec(_) => ErrorCode::InvalidSpec,
            Self::InvalidClause(_) => ErrorCode::InvalidClause,
            Self::MissingCoordinates(_) => ErrorCode::MissingCoordinates,
            Self::ClaimedSizeExceedsBuffer(_) => ErrorCode::ClaimedSizeExceedsBuffer,
            Self::UnknownNodeLabel(_) => ErrorCode::UnknownNodeLabel,
            Self::UnknownRelationshipType(_) => ErrorCode::UnknownRelationshipType,
            Self::PropertyTypeMismatch(_) => ErrorCode::PropertyTypeMismatch,
            Self::IoError(_) => ErrorCode::IoError,
        }
    }
}
