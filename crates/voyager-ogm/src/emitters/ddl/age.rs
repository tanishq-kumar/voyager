//! Apache AGE PostgreSQL index DDL emitters.

use super::{EntityDdlKind, EntityDdlSpec, is_pure_index_field};
use crate::emitters::age::DEFAULT_AGE_GRAPH;
use crate::error::{Error, Result};
use crate::ident::{self, IdentKind};
use crate::schema::{DdlDialect, IndexType, canonical_fulltext_index_name};

pub(crate) fn emit_age_entity_index_ddl(
    spec: &EntityDdlSpec<'_>,
    graph_name: Option<&str>,
    is_drop: bool,
) -> Result<Vec<String>> {
    let target_graph = graph_name.unwrap_or(DEFAULT_AGE_GRAPH);
    let quoted_graph = ident::age::quote_graph_name_schema(target_graph)?;
    let quoted_label = ident::age::quote_ident(spec.label_or_type)?;

    if spec.kind == EntityDdlKind::Relationship {
        let op_label = if is_drop {
            "DROP INDEX"
        } else {
            "CREATE INDEX"
        };
        return Err(Error::UnsupportedDialect {
            dialect: "Apache AGE".to_string(),
            feature: format!(
                "Cypher '{op_label}' queries on relationships. Indexes in Apache AGE must be defined directly on the underlying PostgreSQL relational tables (e.g. {op_label} ON {quoted_graph}.{quoted_label} ...)."
            ),
        });
    }

    let has_vector = spec
        .fields
        .values()
        .any(|f| f.index_type == Some(IndexType::Vector));
    if has_vector {
        return Err(Error::UnsupportedFeature {
            dialect: "Apache AGE".to_string(),
            feature: format!(
                "vector indexes on '{}'. Apache AGE stores properties in agtype, so there is no vector column to index",
                spec.label_or_type
            ),
        });
    }

    let mut statements = Vec::new();
    let has_fulltext = !spec.fulltext_indexes.is_empty();
    if is_drop {
        if !has_fulltext {
            return Ok(statements);
        }
        for ft in spec.fulltext_indexes {
            let idx_name = if ft.name.is_empty() {
                canonical_fulltext_index_name(spec.label_or_type, &ft.properties, DdlDialect::Age)
            } else {
                ft.name.clone()
            };
            let q_idx = ident::sql_pgq::quote_object_ident_if_needed(IdentKind::Index, &idx_name)?;
            statements.push(format!("DROP INDEX IF EXISTS {quoted_graph}.{q_idx};"));
        }
        return Ok(statements);
    }

    let has_plain_index = spec
        .fields
        .values()
        .any(|f| is_pure_index_field(f) && f.index_type != Some(IndexType::Vector));
    if !has_fulltext {
        if has_plain_index {
            return Err(Error::UnsupportedDialect {
                dialect: "Apache AGE".to_string(),
                feature: format!(
                    "Cypher 'CREATE INDEX' queries. Indexes and constraints in Apache AGE must be defined directly on the underlying PostgreSQL relational tables (e.g. CREATE INDEX ON {quoted_graph}.{quoted_label} USING gin (properties))."
                ),
            });
        }
        return Ok(statements);
    }

    for ft in spec.fulltext_indexes {
        let idx_name = if ft.name.is_empty() {
            canonical_fulltext_index_name(spec.label_or_type, &ft.properties, DdlDialect::Age)
        } else {
            ft.name.clone()
        };
        let q_idx = ident::sql_pgq::quote_object_ident_if_needed(IdentKind::Index, &idx_name)?;
        let analyzer = match ft.analyzer.as_deref() {
            Some("standard") | None | Some("") => "english",
            Some(other) => other,
        };
        ident::age::validate_analyzer(analyzer)?;
        let analyzer_literal = ident::sql_pgq::quote_string_literal(analyzer)?;
        let expr = ft
            .properties
            .iter()
            .map(|p| {
                let prop_literal = ident::age::quote_property_key_literal(p)?;
                Ok(format!("(properties->>{prop_literal}::text)"))
            })
            .collect::<Result<Vec<_>>>()?
            .join(" || ' ' || ");
        statements.push(format!(
            "CREATE INDEX IF NOT EXISTS {q_idx} ON {quoted_graph}.{quoted_label} USING gin (to_tsvector({analyzer_literal}, {expr}));"
        ));
    }

    Ok(statements)
}

#[cfg(feature = "migrations")]
pub(crate) fn emit_age_single_constraint_ddl(
    req: &super::SingleConstraintDdlRequest<'_>,
    graph_name: Option<&str>,
    unsupported: &mut Vec<String>,
) -> Result<Vec<String>> {
    ident::age::quote_ident(req.label_or_type)?;
    if let Some(g) = graph_name {
        ident::age::quote_graph_name_schema(g)?;
    }
    unsupported.push(format!(
        "Apache AGE does not support portable constraint DDL on '{}'",
        req.label_or_type
    ));
    Ok(Vec::new())
}

pub(crate) fn validate_age_entity_identifiers(
    spec: &EntityDdlSpec<'_>,
    graph_name: Option<&str>,
) -> Result<()> {
    let target_graph = graph_name.unwrap_or(DEFAULT_AGE_GRAPH);
    ident::age::quote_graph_name_schema(target_graph)?;
    ident::age::quote_ident(spec.label_or_type)?;
    Ok(())
}
