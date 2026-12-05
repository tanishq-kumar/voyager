//! Native-code classification of database errors for circuit-breaker accounting.

use voyager_drivers::circuit::{ErrorClassification, classify_net_error};
use voyager_drivers::{DatabaseErrorDetails, NetError};

fn database_error(message: &str) -> NetError {
    NetError::DatabaseError(Box::new(DatabaseErrorDetails::new(message)))
}

#[test]
fn connection_class_sqlstates_are_transient() {
    for message in [
        "FATAL: sorry, too many clients already (SQLSTATE 53300)",
        "FATAL: terminating connection due to administrator command (SQLSTATE 57P01)",
        "FATAL: terminating connection because of crash of another server process (SQLSTATE 57P02)",
        "FATAL: cannot connect now (SQLSTATE 57P03)",
        "connection failure (SQLSTATE 08006)",
    ] {
        assert_eq!(
            classify_net_error(&database_error(message)),
            ErrorClassification::Transient,
            "{message}"
        );
    }
}

#[test]
fn query_class_sqlstates_are_semantic() {
    for message in [
        "ERROR: syntax error at or near \"SELEC\" (SQLSTATE 42601)",
        "ERROR: duplicate key value violates unique constraint (SQLSTATE 23505)",
        "Neo.ClientError.Statement.SyntaxError: Invalid input 'R'",
    ] {
        assert_eq!(
            classify_net_error(&database_error(message)),
            ErrorClassification::Semantic,
            "{message}"
        );
    }
}
