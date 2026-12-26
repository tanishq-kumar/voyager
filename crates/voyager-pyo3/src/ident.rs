//! Python bindings for per-dialect identifier validation and quoting.

use pyo3::prelude::*;
use pyo3::types::PyAny;

use crate::errors::make_input_value_err;

fn validate_graph_name_rs(name: &str, dialect: Option<&str>) -> Result<String, voyager_ogm::Error> {
    let normalized = dialect.map(str::trim).unwrap_or("").to_ascii_lowercase();
    let result = match normalized.as_str() {
        "age" | "apache_age" | "postgres_age" => voyager_ogm::ident::age::validate_graph_name(name),
        "falkordb" | "falkor" | "falkordbs" | "redis" | "rediss" | "valkey" | "valkeys" => {
            voyager_ogm::ident::falkordb::validate_graph_name(name)
        }
        "duck_pgq" | "duckpgq" | "duckdb" => voyager_ogm::ident::duckdb::validate_graph_name(name),
        _ => voyager_ogm::ident::sql_pgq::validate_graph_name(name),
    };
    result.map(|()| name.to_string())
}

/// Validates a graph name for the selected dialect and returns it unchanged.
#[pyfunction]
#[pyo3(signature = (name, dialect=None))]
fn validate_graph_name(name: &Bound<'_, PyAny>, dialect: Option<&str>) -> PyResult<String> {
    let name = name
        .extract::<String>()
        .map_err(|_| make_input_value_err("Invalid graph name: expected a string"))?;
    validate_graph_name_rs(&name, dialect).map_err(|err| make_input_value_err(err.to_string()))
}

/// Formats one SQL identifier as a double-quoted identifier.
#[pyfunction]
fn quote_sql_ident(ident: &str) -> PyResult<String> {
    voyager_ogm::ident::sql_pgq::quote_ident(ident)
        .map_err(|err| make_input_value_err(err.to_string()))
}

/// Formats a possibly qualified SQL identifier, preserving validly quoted segments.
#[pyfunction]
fn quote_qualified_sql_ident(ident: &str) -> PyResult<String> {
    voyager_ogm::ident::sql_pgq::quote_qualified_ident_preserving_valid_quoted(ident)
        .map_err(|err| make_input_value_err(err.to_string()))
}

/// Formats one DuckDB identifier as a double-quoted identifier.
#[pyfunction]
fn quote_duckdb_ident(ident: &str) -> PyResult<String> {
    voyager_ogm::ident::duckdb::quote_ident(ident)
        .map_err(|err| make_input_value_err(err.to_string()))
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_function(wrap_pyfunction!(validate_graph_name, module)?)?;
    module.add_function(wrap_pyfunction!(quote_sql_ident, module)?)?;
    module.add_function(wrap_pyfunction!(quote_qualified_sql_ident, module)?)?;
    module.add_function(wrap_pyfunction!(quote_duckdb_ident, module)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dialect_rules_match_the_shared_module() {
        assert_eq!(
            validate_graph_name_rs("Graph_123", None).unwrap(),
            "Graph_123"
        );
        assert_eq!(
            validate_graph_name_rs("zz_graph-a.b", Some("falkordb")).unwrap(),
            "zz_graph-a.b"
        );
        assert!(validate_graph_name_rs("zz_graph-a.b", None).is_err());
        assert!(validate_graph_name_rs("zz_graph\n", None).is_err());
        assert!(validate_graph_name_rs("zz_graph\n", Some("age")).is_err());
        assert!(validate_graph_name_rs("zz_graph\n", Some("falkordb")).is_err());
    }
}
