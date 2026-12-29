//! DuckDB / DuckPGQ DDL validation and index/constraint emitters.

use super::{EntityDdlSpec, is_pure_index_field, quote_sql_object_ident_if_needed};
use crate::error::Result;
use crate::ident::{self, IdentKind};
use crate::schema::{DdlDialect, IndexType, VectorSimilarity, canonical_vector_index_name};

/// Validates a DuckPGQ property-graph DDL graph name.
///
/// DuckPGQ emits the graph name unquoted, so the name must match
/// `[A-Za-z_][A-Za-z0-9_]{0,62}`. Any other name (including quotes, hyphens,
/// dots, spaces and names longer than 63 characters) raises `INVALID_INPUT`.
pub fn validate_duckpgq_graph_name(graph_name: &str) -> Result<()> {
    ident::duckdb::validate_graph_name(graph_name)
}

pub(crate) fn emit_duckdb_entity_index_ddl(
    spec: &EntityDdlSpec<'_>,
    is_drop: bool,
) -> Result<Vec<String>> {
    let table = spec.sql_table_name();
    let q_table = ident::duckdb::quote_ident(&table)?;
    let mut statements = Vec::new();

    for field in spec.fields.values() {
        if !is_pure_index_field(field) {
            continue;
        }
        let q_col = ident::duckdb::quote_ident(&field.name)?;
        let custom_name = field
            .vector_config
            .as_ref()
            .and_then(|vc| vc.index_name.clone());
        let idx_name = custom_name.unwrap_or_else(|| {
            if field.index_type == Some(IndexType::Vector) {
                canonical_vector_index_name(spec.label_or_type, &field.name, DdlDialect::DuckDb)
            } else {
                format!("idx_{table}_{}", field.name)
            }
        });
        let q_idx = quote_sql_object_ident_if_needed(IdentKind::Index, &idx_name, true)?;
        if is_drop {
            statements.push(format!("DROP INDEX IF EXISTS {q_idx};"));
        } else if field.index_type == Some(IndexType::Vector) {
            let metric = if let Some(ref vc) = field.vector_config {
                vc.similarity.metric_for(DdlDialect::DuckDb)
            } else {
                VectorSimilarity::Cosine.metric_for(DdlDialect::DuckDb)
            };
            statements.push(format!(
                "CREATE INDEX IF NOT EXISTS {q_idx} ON {q_table} USING HNSW ({q_col}) WITH (metric = '{metric}');"
            ));
        } else {
            statements.push(format!(
                "CREATE INDEX IF NOT EXISTS {q_idx} ON {q_table} ({q_col});"
            ));
        }
    }

    for ft in spec.fulltext_indexes {
        if is_drop {
            let table_lit = ident::duckdb::quote_string_literal(&table)?;
            statements.push(format!("PRAGMA drop_fts_index({table_lit});"));
        } else {
            let pk = spec.duckdb_fts_pk()?;
            let table_lit = ident::duckdb::quote_string_literal(&table)?;
            let pk_lit = ident::duckdb::quote_string_literal(&pk)?;
            let props_str = ft
                .properties
                .iter()
                .map(|p| ident::duckdb::quote_string_literal(p))
                .collect::<Result<Vec<_>>>()?
                .join(", ");
            statements.push(format!(
                "PRAGMA create_fts_index({table_lit}, {pk_lit}, {props_str}, overwrite=1);"
            ));
        }
    }

    Ok(statements)
}

pub(crate) fn emit_duckdb_entity_constraint_ddl(
    spec: &EntityDdlSpec<'_>,
    is_drop: bool,
) -> Result<Vec<String>> {
    let table = spec.sql_table_name();
    let q_table = ident::duckdb::quote_ident(&table)?;
    let mut statements = Vec::new();
    for field in spec.fields.values() {
        if field.unique && !field.primary_key {
            let q_col = ident::duckdb::quote_ident(&field.name)?;
            let idx_name = format!("uq_{table}_{}", field.name);
            let q_idx = quote_sql_object_ident_if_needed(IdentKind::Constraint, &idx_name, true)?;
            if is_drop {
                statements.push(format!("DROP INDEX IF EXISTS {q_idx};"));
            } else {
                statements.push(format!(
                    "CREATE UNIQUE INDEX IF NOT EXISTS {q_idx} ON {q_table} ({q_col});"
                ));
            }
        }
    }
    Ok(statements)
}
