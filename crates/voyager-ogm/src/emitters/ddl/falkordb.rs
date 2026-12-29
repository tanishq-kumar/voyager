//! FalkorDB index and constraint DDL emitters.

use super::{EntityDdlKind, EntityDdlSpec, is_pure_index_field};
use crate::error::Result;
use crate::ident::{self, IdentKind};
use crate::schema::{DEFAULT_VECTOR_DIMENSIONS, DdlDialect, IndexType, VectorSimilarity};

/// Default graph key name for FalkorDB constraint DDL when no explicit graph name is supplied.
pub const DEFAULT_FALKORDB_GRAPH: &str = "voyager_graph";

fn resolve_falkordb_graph_name(graph_name: Option<&str>) -> Result<&str> {
    let target = graph_name.unwrap_or(DEFAULT_FALKORDB_GRAPH);
    ident::falkordb::validate_graph_name(target)?;
    Ok(target)
}

fn falkordb_command_keyword(kind: EntityDdlKind) -> &'static str {
    match kind {
        EntityDdlKind::Node => "NODE",
        EntityDdlKind::Relationship => "RELATIONSHIP",
    }
}

pub(crate) fn emit_falkordb_entity_index_ddl(
    spec: &EntityDdlSpec<'_>,
    is_drop: bool,
) -> Result<Vec<String>> {
    let q_label = ident::falkordb::quote_ident(spec.label_or_type)?;
    let var = spec.cypher_var();
    let pattern_head = spec.cypher_pattern(&q_label);
    let verb = if is_drop { "DROP" } else { "CREATE" };
    let mut statements = Vec::new();

    for field in spec.fields.values() {
        if !is_pure_index_field(field) {
            continue;
        }
        let q_prop = ident::falkordb::quote_ident(&field.name)?;
        if field.index_type == Some(IndexType::Vector) {
            if is_drop {
                statements.push(format!(
                    "DROP VECTOR INDEX FOR {pattern_head} ON ({var}.{q_prop})"
                ));
            } else {
                let (dims, sim) = if let Some(ref vc) = field.vector_config {
                    (
                        vc.dimensions,
                        vc.similarity.metric_for(DdlDialect::FalkorDb),
                    )
                } else {
                    (
                        DEFAULT_VECTOR_DIMENSIONS,
                        VectorSimilarity::Cosine.metric_for(DdlDialect::FalkorDb),
                    )
                };
                statements.push(format!(
                    "CREATE VECTOR INDEX FOR {pattern_head} ON ({var}.{q_prop}) OPTIONS {{dimension: {dims}, similarityFunction: '{sim}'}}"
                ));
            }
        } else {
            statements.push(format!(
                "{verb} INDEX FOR {pattern_head} ON ({var}.{q_prop})"
            ));
        }
    }

    for ft in spec.fulltext_indexes {
        let props_str = ft
            .properties
            .iter()
            .map(|p| Ok(format!("{var}.{}", ident::falkordb::quote_ident(p)?)))
            .collect::<Result<Vec<_>>>()?
            .join(", ");
        statements.push(format!(
            "{verb} FULLTEXT INDEX FOR {pattern_head} ON ({props_str})"
        ));
    }

    Ok(statements)
}

#[cfg(feature = "migrations")]
pub(crate) fn emit_falkordb_single_constraint_ddl(
    req: &super::SingleConstraintDdlRequest<'_>,
    graph_name: Option<&str>,
    unsupported: &mut Vec<String>,
) -> Result<Vec<String>> {
    use std::collections::BTreeMap;

    use crate::schema::{FieldDescriptor, FieldType};
    use crate::schema_ir::{ConstraintKind, EntityKind};

    let mut fields = BTreeMap::new();
    for prop in req.properties {
        let mut fd = FieldDescriptor::new(prop, FieldType::String);
        match req.kind {
            ConstraintKind::Unique => fd.unique = true,
            ConstraintKind::Exists => {
                fd.nullable = false;
                fd.nullable_explicit = Some(false);
            }
            ConstraintKind::Key | ConstraintKind::Type => {
                unsupported.push(format!(
                    "FalkorDB does not support {:?} constraint on '{}({prop})'",
                    req.kind, req.label_or_type
                ));
                continue;
            }
        }
        fields.insert(prop.clone(), fd);
    }
    let spec = EntityDdlSpec {
        kind: match req.entity {
            EntityKind::Node => EntityDdlKind::Node,
            EntityKind::Relationship => EntityDdlKind::Relationship,
        },
        label_or_type: req.label_or_type,
        fields: &fields,
        fulltext_indexes: &[],
        primary_key: None,
        rel_for_duckdb_pk: None,
    };
    emit_falkordb_constraint_commands(&spec, graph_name, req.is_drop)
}

pub(crate) fn emit_falkordb_constraint_commands(
    spec: &EntityDdlSpec<'_>,
    graph_name: Option<&str>,
    is_drop: bool,
) -> Result<Vec<String>> {
    let target_graph = resolve_falkordb_graph_name(graph_name)?;
    let q_label = ident::falkordb::quote_ident(spec.label_or_type)?;
    let has_constraints = spec
        .fields
        .values()
        .any(|field| field.unique || field.primary_key || field.emits_existence_constraint());
    if !has_constraints {
        return Ok(Vec::new());
    }
    ident::falkordb::validate_constraint_token(IdentKind::Label, spec.label_or_type)?;
    for field in spec.fields.values() {
        if field.unique || field.primary_key || field.emits_existence_constraint() {
            ident::falkordb::validate_constraint_token(IdentKind::Property, &field.name)?;
        }
    }

    let entity_kw = falkordb_command_keyword(spec.kind);
    let var = spec.cypher_var();
    let pattern_head = spec.cypher_pattern(&q_label);
    let mut statements = Vec::new();
    for field in spec.fields.values() {
        let db_name = &field.name;
        let is_unique = field.unique || field.primary_key;
        let is_mandatory = field.emits_existence_constraint();
        if !is_unique && !is_mandatory {
            continue;
        }
        if is_unique {
            let q_prop = ident::falkordb::quote_ident(db_name)?;
            let pattern = format!("FOR {pattern_head} ON ({var}.{q_prop})");
            if is_drop {
                statements.push(format!(
                    "GRAPH.CONSTRAINT DROP {target_graph} UNIQUE {entity_kw} {} PROPERTIES 1 {db_name}",
                    spec.label_or_type
                ));
                statements.push(format!("DROP INDEX {pattern}"));
            } else {
                statements.push(format!("CREATE INDEX {pattern}"));
                statements.push(format!(
                    "GRAPH.CONSTRAINT CREATE {target_graph} UNIQUE {entity_kw} {} PROPERTIES 1 {db_name}",
                    spec.label_or_type
                ));
            }
        }
        if is_mandatory {
            let verb = if is_drop { "DROP" } else { "CREATE" };
            statements.push(format!(
                "GRAPH.CONSTRAINT {verb} {target_graph} MANDATORY {entity_kw} {} PROPERTIES 1 {db_name}",
                spec.label_or_type
            ));
        }
    }
    Ok(statements)
}
