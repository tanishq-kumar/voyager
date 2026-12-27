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
    /// - **Fix:** Use a supported dialect name (`cypher`, `cypher_25`, `falkordb`, `age`,
    ///   `iso_gql`, `sql_pgq`, `duck_pgq`) or switch to a dialect that supports the operation.
    ///
    /// ```rust
    /// use voyager_ogm::{CompileOptions, Dialect, QueryBuilder};
    ///
    /// let mut builder = QueryBuilder::new();
    /// builder
    ///     .match_node(Some("p"), vec!["Person"])
    ///     .field("p", "name", None::<String>);
    /// let compiled = builder.compile(Dialect::Cypher, &CompileOptions::default())?;
    /// assert!(compiled.statement.starts_with("MATCH"));
    /// # Ok::<(), voyager_ogm::Error>(())
    /// ```
    UnsupportedDialect,
    /// The target dialect does not support a query construct or function, or the connected engine
    /// does not support the requested operation.
    ///
    /// - **Cause (`engine`):** The AST contains a feature (such as an `EXISTS` subquery on
    ///   FalkorDB or a Cypher graph-introspection function on SQL/PGQ) that cannot be represented
    ///   in the target dialect, an engine-target guard found a literal the target engine rejects
    ///   (such as a zoned time or a duration outside Memgraph's day/time grammar on Memgraph), or
    ///   a connection-level operation is unsupported on the connected server, such as explicit
    ///   transactions or plan-only `EXPLAIN` on FalkorDB over Bolt or `COPY` streaming on
    ///   PostgreSQL.
    /// - **Engines:** All.
    /// - **Fix:** Rewrite the query using portable constructs supported by the target dialect or
    ///   engine, compile for a dialect or engine target that implements the feature, or use a
    ///   supported connection-level operation such as auto-commit statements on FalkorDB over Bolt.
    ///
    /// ```rust
    /// use voyager_ogm::builder::QueryBuilder;
    ///
    /// let mut builder = QueryBuilder::new();
    /// // Replace unbounded hops on SQL/PGQ with an explicit upper bound:
    /// builder
    ///     .r#match()
    ///     .node(Some("a"), vec!["Person"])
    ///     .to(vec!["KNOWS"], None::<String>)
    ///     .hops(1, 3)
    ///     .node(Some("b"), vec!["Person"])
    ///     .r#return()
    ///     .field("a", "name", None::<String>);
    /// let (arena, root) = builder.try_build()?;
    /// assert!(!arena.get(root).is_err());
    /// # Ok::<(), voyager_ogm::Error>(())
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
    /// ```rust
    /// use voyager_ogm::schema::{NodeSchema, SchemaRegistry};
    ///
    /// let registry = SchemaRegistry::new();
    /// let person_schema = NodeSchema::new("Person", vec!["Person".to_string()]);
    /// registry.register_node(person_schema)?;
    /// # Ok::<(), voyager_ogm::Error>(())
    /// ```
    UnknownNodeLabel,
    /// A graph or schema namespace referenced by the query does not exist on the database.
    ///
    /// - **Cause (`user`):** The server could not resolve the requested graph or schema
    ///   namespace (`3F000` invalid schema name, or a missing SQL/PGQ property graph).
    /// - **Engines:** All.
    /// - **Fix:** Create the graph or schema, or correct its name in the query or connection.
    ///
    /// ```text
    /// Match the graph name to a graph registered on the target server.
    /// ```
    UnknownGraph,
    /// A relationship type referenced by the query or operation is not registered in the schema.
    ///
    /// - **Cause (`user`):** Schema validation checked the relationship type against the active
    ///   `SchemaRegistry` and found no matching edge definition.
    /// - **Engines:** All.
    /// - **Fix:** Register the relationship model with `SchemaRegistry` before validating, or fix
    ///   the typo in the relationship type.
    ///
    /// ```rust
    /// use voyager_ogm::schema::{RelationshipSchema, SchemaRegistry};
    ///
    /// let registry = SchemaRegistry::new();
    /// let knows_schema = RelationshipSchema::new("Knows", "KNOWS")
    ///     .with_endpoints(vec!["Person".to_string()], vec!["Person".to_string()]);
    /// registry.register_relationship(knows_schema)?;
    /// # Ok::<(), voyager_ogm::Error>(())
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
    /// A property or column referenced by the query does not exist on the database.
    ///
    /// - **Cause (`user`):** The server rejected a reference to a property or column that is not
    ///   present on the target node, relationship, or table (`42703` undefined column).
    /// - **Engines:** All.
    /// - **Fix:** Declare the property on the model or table, or correct the property name in the
    ///   query.
    ///
    /// ```text
    /// Match the property name to the model schema before executing the query.
    /// ```
    UnknownProperty,
    /// A write violated a unique constraint on the database.
    ///
    /// - **Cause (`user`):** The stored data already contains a row or node with the same value for
    ///   a unique-constrained property or column (`23505` unique violation).
    /// - **Engines:** All.
    /// - **Fix:** Use a different value, update the existing record, or remove the duplicate.
    ///
    /// ```text
    /// Choose a unique value for the constrained property before inserting a new record.
    /// ```
    UniqueViolation,
    /// A write omitted a value required by a `NOT NULL` constraint on the database.
    ///
    /// - **Cause (`user`):** The stored row or node has no value for a property or column declared
    ///   as required (`23502` not-null violation).
    /// - **Engines:** All.
    /// - **Fix:** Supply a value for the required property or column before writing the record.
    ///
    /// ```text
    /// Include every required property in the create or update payload.
    /// ```
    NotNullViolation,
    /// The database named in the connection URI or statement does not exist on the server.
    ///
    /// - **Cause (`user`):** The server could not resolve the requested database catalog
    ///   (`3D000` invalid catalog name).
    /// - **Engines:** All.
    /// - **Fix:** Create the database, or correct the database name in the connection URI.
    ///
    /// ```text
    /// Confirm the database name in the URI matches a catalog on the server.
    /// ```
    UnknownDatabase,
    /// The query calls a function or procedure that the database does not provide.
    ///
    /// - **Cause (`engine`):** The server has no function with the requested name and argument
    ///   types (`42883` undefined function).
    /// - **Engines:** All.
    /// - **Fix:** Correct the function name and arguments, install the required extension, or use a
    ///   function supported by the target engine.
    ///
    /// ```text
    /// Check the function name and argument types against the target engine.
    /// ```
    UnknownFunction,
    /// The graph topology schema document uses an unsupported format version.
    ///
    /// - **Cause (`user`):** The serialized topology JSON specifies a schema version that this
    ///   version of Voyager OGM cannot parse.
    /// - **Engines:** All.
    /// - **Fix:** Regenerate the topology document with a compatible Voyager OGM version or
    ///   upgrade Voyager OGM.
    ///
    /// ```rust
    /// use voyager_ogm::builder::QueryBuilder;
    /// use voyager_ogm::topology::GraphTopology;
    ///
    /// let mut builder = QueryBuilder::new();
    /// builder
    ///     .match_node(Some("p"), vec!["Person"])
    ///     .field("p", "name", None::<String>);
    /// let (arena, root) = builder.try_build()?;
    /// let topology = GraphTopology::from_arena(&arena, Some(root));
    /// assert_eq!(topology.nodes.len(), 1);
    /// # Ok::<(), voyager_ogm::Error>(())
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
    /// ```rust
    /// use serde_json::json;
    /// use voyager_ogm::spec::{SpecCompileOptions, compile};
    ///
    /// let spec_json = json!({
    ///     "spec_version": 1,
    ///     "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
    ///     "projections": [["field", "p", "name", "n"]]
    /// });
    /// let compiled = compile(&spec_json, "cypher", &SpecCompileOptions::default())?;
    /// assert_eq!(compiled.compiled.statement, "MATCH (p:Person) RETURN p.name AS n");
    /// # Ok::<(), voyager_ogm::spec::SpecError>(())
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
    /// ```rust
    /// use voyager_ogm::builder::QueryBuilder;
    /// use voyager_ogm::emitters::CypherEmitter;
    /// use voyager_ogm::visitor::AstVisitor;
    ///
    /// let mut builder = QueryBuilder::new();
    /// builder
    ///     .match_node(Some("n"), vec!["Person"])
    ///     .field("n", "name", None::<String>);
    /// let (arena, root) = builder.try_build()?;
    /// let mut emitter = CypherEmitter::new();
    /// let compiled = emitter.visit_query(&arena, root)?;
    /// assert!(compiled.statement.starts_with("MATCH"));
    /// # Ok::<(), voyager_ogm::Error>(())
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
    /// Two or more registered models match an element's labels equally well.
    ///
    /// - **Cause (`user`):** A loaded label set matches more than one declared model with the
    ///   same required-label signature, so no deterministic model can be chosen.
    /// - **Engines:** All.
    /// - **Fix:** Declare a single model that lists every label in the loaded set, or declare
    ///   distinct signatures so exactly one model matches.
    ///
    /// ```text
    /// registry.resolve_signature(["Person", "Employee"])
    /// ```
    AmbiguousModel,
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
    /// A schema migration definition, ordering chain, or step execution failed.
    ///
    /// - **Cause (`user`):** The migrations directory had an invalid revision file, broken
    ///   parent chain, duplicate revision id, cycle, missing target revision, or failed step.
    /// - **Engines:** All.
    /// - **Fix:** Run `voyager migrate lint` or `voyager migrate validate`.
    ///
    /// ```text
    /// voyager migrate validate --dir migrations
    /// ```
    MigrationError,
    /// A migration file's SHA-256 checksum does not match `voyager.sum` or the database record.
    ///
    /// - **Cause (`user`):** An already-applied migration or `voyager.sum` entry was modified.
    /// - **Engines:** All.
    /// - **Fix:** Revert edits to applied migrations and add a new forward revision instead.
    ///
    /// ```text
    /// voyager migrate validate --dir migrations --uri bolt://127.0.0.1:7687
    /// ```
    MigrationChecksumMismatch,
    /// Another migration runner currently holds an active lease lock on the target database.
    ///
    /// - **Cause (`transient`):** Two migration processes tried to apply concurrently.
    /// - **Engines:** All.
    /// - **Fix:** Wait for the active migration run or its lease TTL to finish before retrying.
    ///
    /// ```text
    /// Retry after the active migration lock lease completes or expires.
    /// ```
    MigrationLocked,
    /// A migration run was refused by a configured safety guardrail.
    ///
    /// - **Cause (`user`):** `read_only`, `protected` without explicit allowance, or `--plan-hash`
    ///   mismatch blocked execution.
    /// - **Engines:** All.
    /// - **Fix:** Review the plan and pass the matching `--plan-hash` or allow destructive steps.
    ///
    /// ```text
    /// voyager migrate apply --uri bolt://127.0.0.1:7687 --plan-hash sha256:...
    /// ```
    MigrationGuardrailBlocked,
    /// An interrupted or failed migration run is recorded in progress on the database.
    ///
    /// - **Cause (`user`):** A prior run stopped mid-revision and `--resume` was not specified.
    /// - **Engines:** All.
    /// - **Fix:** Inspect `voyager migrate status` and pass `--resume` to finish the run.
    ///
    /// ```text
    /// voyager migrate apply --uri bolt://127.0.0.1:7687 --resume
    /// ```
    MigrationInProgress,
    /// A migration or drift CI check (`--check`) failed because pending changes or drift exist.
    ///
    /// - **Cause (`user`):** Pending revisions or schema drift were detected under `--check`.
    /// - **Engines:** All.
    /// - **Fix:** Apply pending migrations or reconcile declared models with the live database.
    ///
    /// ```text
    /// voyager migrate drift --uri bolt://127.0.0.1:7687 --schema schema.json --check
    /// ```
    MigrationCheckFailed,
    /// Project configuration discovery, parsing, validation, or profile lookup failed.
    ///
    /// - **Cause (`user`):** `voyager.toml`, `.voyager.local.toml`, `pyproject.toml [tool.voyager]`,
    ///   or user config contained invalid TOML, conflicting files, a plaintext `password` in
    ///   `voyager.toml`, or a missing profile name.
    /// - **Engines:** All.
    /// - **Fix:** Inspect `voyager config show` and move passwords to `password_env` or `.voyager.local.toml`.
    ///
    /// ```text
    /// voyager config show -f json
    /// ```
    ConfigError,
    /// Executing `[project] schema_command` was refused because it is not trusted.
    ///
    /// - **Cause (`user`):** `[project] schema_command` has not been approved via `voyager trust`
    ///   or `--trust-schema-command`.
    /// - **Engines:** All.
    /// - **Fix:** Review `schema_command` in `voyager.toml` and run `voyager trust` or pass `--trust-schema-command`.
    ///
    /// ```text
    /// voyager trust
    /// ```
    UntrustedSchemaCommand,
    /// The Schema Spec v1 JSON document failed structural or semantic validation.
    ///
    /// - **Cause (`user`):** The schema JSON is malformed, specifies an unsupported
    ///   `schema_version`, or contains an empty node or relationship name.
    /// - **Engines:** All.
    /// - **Fix:** Fix the Schema Spec v1 JSON document so `schema_version` is `1` and all
    ///   node and relationship names are valid.
    ///
    /// ```rust
    /// use voyager_ogm::schema_ir::SchemaDocument;
    ///
    /// let json_str = SchemaDocument::new_declared().to_json_string()?;
    /// let doc = SchemaDocument::from_json_str(&json_str)?;
    /// assert_eq!(doc.schema_version, 1);
    /// # Ok::<(), voyager_ogm::Error>(())
    /// ```
    InvalidSchema,
    /// A write or schema-mutating operation was rejected in read-only mode.
    ///
    /// - **Cause (`user`):** A mutating AST query or wire-level write statement was
    ///   executed on a read-only session or connection.
    /// - **Engines:** All.
    /// - **Fix:** Run read-only queries or open a writable session.
    ///
    /// ```text
    /// Use Session(uri, read_only=False) for mutations.
    /// ```
    ReadOnlyViolation,
    /// Read-only enforcement was requested for a backend or caller-supplied handle that cannot enforce it.
    ///
    /// - **Cause (`user`):** The backend is embedded (for example in-memory DuckDB) or the caller
    ///   supplied an already-open handle that is not read-only, so Voyager cannot reject writes
    ///   before they run.
    /// - **Engines:** All.
    /// - **Fix:** Pass a URI so Voyager opens the connection read-only, or use a read-only handle
    ///   such as `NativeClient.connect_read_only(...)`.
    ReadOnlyUnsupported,
    /// A destructive clause or schema drop was blocked on a protected session.
    ///
    /// - **Cause (`user`):** A `DELETE`, `DETACH DELETE`, `REMOVE`, or schema drop
    ///   operation was issued on a `protected` session without `allow_destructive=True`.
    /// - **Engines:** All.
    /// - **Fix:** Remove the destructive operation or pass `allow_destructive=True`.
    ///
    /// ```text
    /// Session.from_profile("staging", allow_destructive=True)
    /// ```
    DestructiveOperationBlocked,
    /// Cannot execute a SQL/PGQ query because the PostgreSQL server has no SQL/PGQ support.
    ///
    /// - **Cause (`engine`):** The PostgreSQL server does not expose SQL/PGQ catalogs.
    ///   No released PostgreSQL version has SQL/PGQ (it was reverted before PostgreSQL 19 GA
    ///   and removed from master, and the PostgreSQL 20 development branch has no SQL/PGQ
    ///   grammar); the `sql_pgq` dialect stays experimental and is tested against a
    ///   PostgreSQL 19 Beta 1-3 build. DuckDB with DuckPGQ is the generally available SQL/PGQ
    ///   target Voyager supports today, while other databases such as Oracle Database 23ai
    ///   ship SQL/PGQ (`GRAPH_TABLE`) but are not Voyager targets yet.
    /// - **Engines:** PostgreSQL.
    /// - **Fix:** Use DuckDB with DuckPGQ (`duck_pgq`), Apache AGE (`age://`), or a
    ///   PostgreSQL 19 Beta 1-3 build for the experimental `sql_pgq` dialect.
    ///
    /// ```text
    /// Use DuckDB with DuckPGQ, Apache AGE, or a PostgreSQL 19 Beta 1-3 build.
    /// ```
    PostgresPgqUnavailable,
    /// The Query Spec JSON document is not canonically formatted (`voyager fmt --check`).
    ///
    /// - **Cause (`user`):** Formatting differences were found relative to canonical Spec JSON.
    /// - **Engines:** All.
    /// - **Fix:** Run `voyager fmt <spec.json>` to format the file in place.
    ///
    /// ```text
    /// voyager fmt query.spec.json
    /// ```
    FmtCheckFailed,
    /// An interactive confirmation prompt was required in a non-interactive environment.
    ///
    /// - **Cause (`user`):** The command ran without a terminal, under `CI=true`, or with
    ///   `--non-interactive` and could not prompt.
    /// - **Engines:** All.
    /// - **Fix:** Re-run the command with `--yes`.
    ///
    /// ```text
    /// voyager --non-interactive --yes <subcommand>
    /// ```
    NonInteractivePrompt,
    /// An invalid connection URI, driver argument, CLI flag, or graph name was supplied.
    ///
    /// - **Cause (`user`):** Input validation rejected an argument, identifier, or CLI option.
    /// - **Engines:** All.
    /// - **Fix:** Provide a valid driver, URI, graph name, or CLI argument.
    ///
    /// ```text
    /// voyager errors INVALID_SPEC
    /// ```
    InvalidInput,
    /// PostgreSQL or Apache AGE query text ends inside a string, quoted identifier, comment, or
    /// dollar-quoted string.
    ///
    /// - **Cause (`user`):** The statement could not be lexed to the end, so the driver refuses to
    ///   classify it for COPY or read-only guardrails.
    /// - **Engines:** PostgreSQL and Apache AGE.
    /// - **Fix:** Close the construct named in the message at the reported byte offset.
    ///
    /// ```text
    /// session.execute("SELECT 'unterminated")
    /// ```
    UnterminatedQueryText,
}

include!("error_codes_gen.rs");

impl ErrorCode {
    /// Parses a symbolic `SCREAMING_SNAKE_CASE` diagnostic code into an [`ErrorCode`].
    pub fn from_str_code(code: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|variant| variant.as_str() == code)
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
                | Self::UnknownGraph
                | Self::UnknownRelationshipType
                | Self::PropertyTypeMismatch
                | Self::UndeclaredProperty
                | Self::IncompatibleEndpoints
                | Self::UnknownProperty
                | Self::UniqueViolation
                | Self::NotNullViolation
                | Self::UnknownDatabase
                | Self::UnknownFunction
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
                | Self::AmbiguousModel
                | Self::InvalidPath
                | Self::RecursionDepthExceeded
                | Self::ForkedProcessHandle
                | Self::Cancelled
                | Self::UnsupportedOption
                | Self::MigrationError
                | Self::MigrationChecksumMismatch
                | Self::MigrationGuardrailBlocked
                | Self::MigrationInProgress
                | Self::MigrationCheckFailed
                | Self::ConfigError
                | Self::UntrustedSchemaCommand
                | Self::InvalidSchema
                | Self::ReadOnlyViolation
                | Self::ReadOnlyUnsupported
                | Self::DestructiveOperationBlocked
                | Self::PostgresPgqUnavailable
                | Self::FmtCheckFailed
                | Self::NonInteractivePrompt
                | Self::InvalidInput
                | Self::UnterminatedQueryText
        )
    }

    /// Returns `true` if this error represents a transient network, timeout, or pool error.
    pub fn is_transient(&self) -> bool {
        !self.is_semantic()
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
#[non_exhaustive]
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

    /// Two or more registered models match an element's labels equally well.
    #[error("Ambiguous model signature for labels {labels:?}: candidates {candidates:?}")]
    AmbiguousModel {
        /// Loaded labels that were resolved.
        labels: Vec<String>,
        /// Competing model identities, sorted for deterministic diagnostics.
        candidates: Vec<String>,
    },

    /// Invalid query specification dictionary or protocol structure.
    #[error("Invalid query specification: {0}")]
    InvalidSpec(String),

    /// Invalid query clause structure or unsupported operation.
    #[error("Invalid query clause: {0}")]
    InvalidClause(String),

    /// Invalid input rejected before any database I/O.
    #[error("Invalid input: {0}")]
    InvalidInput(String),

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

    /// Schema migration definition, ordering, or execution error.
    #[error("Migration error: {0}")]
    MigrationError(String),

    /// Migration checksum mismatch against `voyager.sum` or database record.
    #[error("Migration checksum mismatch: {0}")]
    MigrationChecksumMismatch(String),

    /// Migration lease lock is held by another runner.
    #[error("Migration locked: {0}")]
    MigrationLocked(String),

    /// Migration blocked by safety guardrail (`read_only`, `protected`, or `plan_hash`).
    #[error("Migration blocked by guardrail: {0}")]
    MigrationGuardrailBlocked(String),

    /// Interrupted migration run requires `--resume`.
    #[error("Migration in progress: {0}")]
    MigrationInProgress(String),

    /// Migration or drift `--check` failed.
    #[error("Migration check failed: {0}")]
    MigrationCheckFailed(String),

    /// Project configuration discovery, parsing, or validation error.
    #[error("Configuration error: {0}")]
    ConfigError(String),

    /// `[project] schema_command` has not been trusted for execution.
    #[error("Untrusted schema_command: {0}")]
    UntrustedSchemaCommand(String),

    /// Invalid Schema Spec v1 JSON document or structural schema content.
    #[error("Invalid schema document: {0}")]
    InvalidSchema(String),

    /// Read-only enforcement requested for a backend or handle that cannot enforce it.
    #[error("Read-only enforcement is not supported: {0}")]
    ReadOnlyUnsupported(String),

    /// Write or schema mutation rejected on a read-only session or connection.
    #[error("Read-only violation: {0}")]
    ReadOnlyViolation(String),

    /// Destructive mutation or schema drop blocked on a protected session.
    #[error("Destructive operation blocked: {0}")]
    DestructiveOperationBlocked(String),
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
            Self::AmbiguousModel { .. } => ErrorCode::AmbiguousModel,
            Self::InvalidSpec(_) => ErrorCode::InvalidSpec,
            Self::InvalidClause(_) => ErrorCode::InvalidClause,
            Self::InvalidInput(_) => ErrorCode::InvalidInput,
            Self::MissingCoordinates(_) => ErrorCode::MissingCoordinates,
            Self::ClaimedSizeExceedsBuffer(_) => ErrorCode::ClaimedSizeExceedsBuffer,
            Self::UnknownNodeLabel(_) => ErrorCode::UnknownNodeLabel,
            Self::UnknownRelationshipType(_) => ErrorCode::UnknownRelationshipType,
            Self::PropertyTypeMismatch(_) => ErrorCode::PropertyTypeMismatch,
            Self::IoError(_) => ErrorCode::IoError,
            Self::MigrationError(_) => ErrorCode::MigrationError,
            Self::MigrationChecksumMismatch(_) => ErrorCode::MigrationChecksumMismatch,
            Self::MigrationLocked(_) => ErrorCode::MigrationLocked,
            Self::MigrationGuardrailBlocked(_) => ErrorCode::MigrationGuardrailBlocked,
            Self::MigrationInProgress(_) => ErrorCode::MigrationInProgress,
            Self::MigrationCheckFailed(_) => ErrorCode::MigrationCheckFailed,
            Self::ConfigError(_) => ErrorCode::ConfigError,
            Self::UntrustedSchemaCommand(_) => ErrorCode::UntrustedSchemaCommand,
            Self::InvalidSchema(_) => ErrorCode::InvalidSchema,
            Self::ReadOnlyUnsupported(_) => ErrorCode::ReadOnlyUnsupported,
            Self::ReadOnlyViolation(_) => ErrorCode::ReadOnlyViolation,
            Self::DestructiveOperationBlocked(_) => ErrorCode::DestructiveOperationBlocked,
        }
    }
}

#[cfg(feature = "serde")]
#[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
impl From<crate::spec::SpecError> for Error {
    fn from(err: crate::spec::SpecError) -> Self {
        let message = err.to_string();
        match err.code() {
            ErrorCode::InvalidSpec => Self::InvalidSpec(message),
            ErrorCode::InvalidClause => Self::InvalidClause(message),
            ErrorCode::UnsupportedDialect => {
                if message.starts_with("Unsupported query dialect:") {
                    Self::UnsupportedDialect {
                        dialect: String::new(),
                        feature: message,
                    }
                } else if let Some((dialect, feature)) = message.split_once(" does not support ") {
                    Self::UnsupportedDialect {
                        dialect: dialect.to_string(),
                        feature: feature.to_string(),
                    }
                } else {
                    Self::UnsupportedDialect {
                        dialect: "query_spec".to_string(),
                        feature: message,
                    }
                }
            }
            ErrorCode::UnsupportedFeature => {
                if let Some(rest) = message.strip_prefix("Dialect '")
                    && let Some((dialect, feature)) =
                        rest.split_once("' does not support feature: ")
                {
                    Self::UnsupportedFeature {
                        dialect: dialect.to_string(),
                        feature: feature.to_string(),
                    }
                } else {
                    Self::UnsupportedFeature {
                        dialect: "query_spec".to_string(),
                        feature: message,
                    }
                }
            }
            ErrorCode::MissingField => Self::MissingField(message),
            ErrorCode::InvalidInput => Self::InvalidInput(message),
            ErrorCode::EmissionError => Self::EmissionError(message),
            ErrorCode::AstInvariantViolation => Self::AstInvariantViolation(message),
            ErrorCode::SchemaError => Self::SchemaError(message),
            ErrorCode::UnknownNodeLabel => Self::UnknownNodeLabel(message),
            ErrorCode::UnknownRelationshipType => Self::UnknownRelationshipType(message),
            ErrorCode::PropertyTypeMismatch => Self::PropertyTypeMismatch(message),
            ErrorCode::MissingCoordinates => Self::MissingCoordinates(message),
            _ => Self::InvalidSpec(message),
        }
    }
}

#[cfg(feature = "serde")]
#[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
impl From<crate::spec::export::SpecExportError> for Error {
    fn from(err: crate::spec::export::SpecExportError) -> Self {
        match err {
            crate::spec::export::SpecExportError::Unsupported { construct } => {
                Self::UnsupportedFeature {
                    dialect: "query_spec".to_string(),
                    feature: construct,
                }
            }
            crate::spec::export::SpecExportError::Invalid(message) => Self::InvalidClause(message),
            crate::spec::export::SpecExportError::InvalidInput(message) => {
                Self::InvalidInput(message)
            }
        }
    }
}

#[cfg(all(test, feature = "serde"))]
mod spec_conversion_tests {
    use super::*;
    use crate::spec::SpecError;
    use crate::spec::export::SpecExportError;

    #[test]
    fn spec_export_error_maps_code_and_converts_to_error() {
        let unsupported = SpecExportError::Unsupported {
            construct: "custom call".to_string(),
        };
        assert_eq!(unsupported.code(), ErrorCode::UnsupportedFeature);
        let converted: Error = unsupported.into();
        assert_eq!(converted.code(), ErrorCode::UnsupportedFeature);
        assert!(converted.to_string().contains("custom call"), "{converted}");

        let invalid = SpecExportError::Invalid("bad ast".to_string());
        assert_eq!(invalid.code(), ErrorCode::InvalidClause);
        let converted_invalid: Error = invalid.into();
        assert_eq!(converted_invalid.code(), ErrorCode::InvalidClause);
        assert!(
            converted_invalid.to_string().contains("bad ast"),
            "{converted_invalid}"
        );

        let invalid_input = SpecExportError::InvalidInput("reserved key".to_string());
        assert_eq!(invalid_input.code(), ErrorCode::InvalidInput);
        let converted_input: Error = invalid_input.into();
        assert_eq!(converted_input.code(), ErrorCode::InvalidInput);
        assert!(
            converted_input.to_string().contains("reserved key"),
            "{converted_input}"
        );
    }

    #[test]
    fn spec_error_converts_to_error_preserving_code() {
        let invalid_spec = SpecError::new(
            ErrorCode::InvalidSpec,
            Some("/matches".to_string()),
            "invalid spec field",
        );
        let err: Error = invalid_spec.into();
        assert_eq!(err.code(), ErrorCode::InvalidSpec);
        assert!(err.to_string().contains("invalid spec field"), "{err}");

        let unsupported = SpecError::new(
            ErrorCode::UnsupportedFeature,
            Some(String::new()),
            "Dialect 'cypher' does not support feature: foo",
        );
        let err: Error = unsupported.into();
        assert_eq!(err.code(), ErrorCode::UnsupportedFeature);
        assert_eq!(
            err.to_string(),
            "Dialect 'cypher' does not support feature: foo"
        );

        let bad_dialect = SpecError::new(
            ErrorCode::UnsupportedDialect,
            None,
            "Unsupported query dialect: 'nope'",
        );
        let err: Error = bad_dialect.into();
        assert_eq!(err.code(), ErrorCode::UnsupportedDialect);
        assert_eq!(err.to_string(), "Unsupported query dialect: 'nope'");
    }
}
