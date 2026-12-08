//! Native PostgreSQL Frontend/Backend Protocol v3.0 implementation and Apache AGE engine.

pub mod agtype;
pub mod auth;
pub mod codec;
pub mod connection;
pub mod message;
pub mod params;
pub mod transaction;

pub use agtype::{
    AgeEdge, AgePath, AgeValue, AgeVertex, age_value_to_arrow_json, age_value_to_canonical_json,
    clean_agtype_string, parse_agtype, rows_to_record_batch, rows_to_record_batch_with_age_columns,
};
pub use auth::{ScramClient, compute_md5_password, generate_client_nonce};
pub use codec::{
    DEFAULT_BUFFER_CAPACITY, DEFAULT_READ_BUFFER_CAPACITY, MAX_PG_MESSAGE_SIZE,
    read_backend_message, write_frontend_message, write_frontend_messages, write_startup_message,
};
pub use connection::{PostgresConnection, PostgresStreamCursor};
pub use message::{
    AuthenticationRequest, BackendMessage, FieldDescription, FrontendMessage, PG_PROTOCOL_V3,
    PgDiagnostic, StartupMessage, TransactionStatus, oids,
};
pub use params::{
    ParameterPlaceholderStyle, PreparedPostgresStatement, prepare_postgres_statement,
    prepare_postgres_statement_with_scs,
};
pub use transaction::PostgresTransaction;
