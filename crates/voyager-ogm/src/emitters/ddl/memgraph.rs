//! Memgraph DDL emitters.

use super::{
    EntityDdlKind, EntityDdlSpec, emit_node_constraint_ddl, emit_node_drop_constraint_ddl,
    emit_node_drop_index_ddl, emit_node_index_ddl, emit_rel_constraint_ddl,
    emit_rel_drop_constraint_ddl, emit_rel_drop_index_ddl, emit_rel_index_ddl, is_pure_index_field,
};
use crate::error::Result;
use crate::ident::{self, IdentKind};
use crate::schema::{
    DEFAULT_MEMGRAPH_VECTOR_CAPACITY, DEFAULT_VECTOR_DIMENSIONS, DdlDialect, IndexType, NodeSchema,
    RelationshipSchema, VectorSimilarity, canonical_fulltext_index_name,
    canonical_vector_index_name,
};

fn quote_memgraph_index_name(name: &str) -> Result<String> {
    ident::cypher::validate_object_name(IdentKind::Index, name)?;
    ident::cypher::quote_ident(name)
}

pub(crate) fn emit_memgraph_entity_index_ddl(
    spec: &EntityDdlSpec<'_>,
    is_drop: bool,
) -> Result<Vec<String>> {
    let q_label = ident::cypher::quote_ident(spec.label_or_type)?;
    let edge_kw = match spec.kind {
        EntityDdlKind::Node => "",
        EntityDdlKind::Relationship => "EDGE ",
    };
    let mut statements = Vec::new();

    for field in spec.fields.values() {
        if !is_pure_index_field(field) {
            continue;
        }
        let q_prop = ident::cypher::quote_ident(&field.name)?;
        if field.index_type == Some(IndexType::Vector) {
            let (dims, metric, custom_name) = if let Some(ref vc) = field.vector_config {
                (
                    vc.dimensions,
                    vc.similarity.metric_for(DdlDialect::Memgraph),
                    vc.index_name.clone(),
                )
            } else {
                (
                    DEFAULT_VECTOR_DIMENSIONS,
                    VectorSimilarity::Cosine.metric_for(DdlDialect::Memgraph),
                    None,
                )
            };
            let idx_name = custom_name.unwrap_or_else(|| {
                canonical_vector_index_name(spec.label_or_type, &field.name, DdlDialect::Memgraph)
            });
            let q_idx = quote_memgraph_index_name(&idx_name)?;
            if is_drop {
                statements.push(format!("DROP VECTOR INDEX {q_idx};"));
            } else {
                statements.push(format!(
                    "CREATE VECTOR {edge_kw}INDEX {q_idx} ON :{q_label}({q_prop}) WITH CONFIG {{\"dimension\": {dims}, \"capacity\": {DEFAULT_MEMGRAPH_VECTOR_CAPACITY}, \"metric\": \"{metric}\"}};"
                ));
            }
        } else if is_drop {
            statements.push(format!("DROP {edge_kw}INDEX ON :{q_label}({q_prop});"));
        } else {
            statements.push(format!("CREATE {edge_kw}INDEX ON :{q_label}({q_prop});"));
        }
    }

    for ft in spec.fulltext_indexes {
        let idx_name = if ft.name.is_empty() {
            canonical_fulltext_index_name(spec.label_or_type, &ft.properties, DdlDialect::Memgraph)
        } else {
            ft.name.clone()
        };
        let q_idx = quote_memgraph_index_name(&idx_name)?;
        if is_drop {
            statements.push(format!("DROP TEXT INDEX {q_idx};"));
        } else {
            let props_str = ft
                .properties
                .iter()
                .map(|p| ident::cypher::quote_ident(p))
                .collect::<Result<Vec<_>>>()?
                .join(", ");
            statements.push(format!(
                "CREATE TEXT {edge_kw}INDEX {q_idx} ON :{q_label}({props_str});"
            ));
        }
    }

    Ok(statements)
}

fn format_memgraph_constraint(verb: &str, q_label: &str, q_prop: &str, assertion: &str) -> String {
    format!("{verb} CONSTRAINT ON (n:{q_label}) ASSERT {assertion};").replace("{prop}", q_prop)
}

#[cfg(feature = "migrations")]
pub(crate) fn emit_memgraph_single_constraint_ddl(
    req: &super::SingleConstraintDdlRequest<'_>,
    unsupported: &mut Vec<String>,
) -> Result<Vec<String>> {
    use crate::schema_ir::{ConstraintKind, EntityKind};

    if req.entity == EntityKind::Relationship {
        unsupported.push(format!(
            "Memgraph does not support relationship constraints on '{}'",
            req.label_or_type
        ));
        return Ok(Vec::new());
    }
    let q_label = ident::cypher::quote_ident(req.label_or_type)?;
    let verb = if req.is_drop { "DROP" } else { "CREATE" };
    let mut stmts = Vec::new();
    for prop in req.properties {
        let q_prop = ident::cypher::quote_ident(prop)?;
        match req.kind {
            ConstraintKind::Unique => stmts.push(format!(
                "{verb} CONSTRAINT ON (n:{q_label}) ASSERT n.{q_prop} IS UNIQUE;"
            )),
            ConstraintKind::Exists => stmts.push(format!(
                "{verb} CONSTRAINT ON (n:{q_label}) ASSERT EXISTS (n.{q_prop});"
            )),
            ConstraintKind::Type => {
                let ft = req
                    .property_type
                    .map(crate::schema::FieldType::parse_str)
                    .unwrap_or(crate::schema::FieldType::String);
                let mg_type = super::cypher::field_type_to_neo4j(&ft);
                stmts.push(format!(
                    "{verb} CONSTRAINT ON (n:{q_label}) ASSERT n.{q_prop} IS TYPED {mg_type};"
                ));
            }
            ConstraintKind::Key => {
                unsupported.push(format!(
                    "Memgraph does not support composite/key constraint on '{}({prop})'",
                    req.label_or_type
                ));
            }
        }
    }
    Ok(stmts)
}

pub(crate) fn emit_memgraph_entity_constraint_ddl(
    spec: &EntityDdlSpec<'_>,
    is_drop: bool,
) -> Result<Vec<String>> {
    if spec.kind == EntityDdlKind::Relationship {
        // Memgraph does not support edge constraints; no-op.
        return Ok(Vec::new());
    }
    let q_label = ident::cypher::quote_ident(spec.label_or_type)?;
    let verb = if is_drop { "DROP" } else { "CREATE" };
    let mut statements = Vec::new();
    for field in spec.fields.values() {
        let q_prop = ident::cypher::quote_ident(&field.name)?;
        // Mirror the Cypher ordering: uniqueness before existence.
        if field.unique || field.primary_key {
            statements.push(format_memgraph_constraint(
                verb,
                &q_label,
                &q_prop,
                "n.{prop} IS UNIQUE",
            ));
        }
        if field.emits_existence_constraint() {
            statements.push(format_memgraph_constraint(
                verb,
                &q_label,
                &q_prop,
                "EXISTS (n.{prop})",
            ));
        }
    }
    Ok(statements)
}

/// Emits Memgraph constraint and index creation statements for a node schema.
pub fn emit_memgraph_node_ddl(node: &NodeSchema) -> Result<Vec<String>> {
    let mut statements = emit_node_constraint_ddl(node, "memgraph", false)?;
    statements.extend(emit_node_index_ddl(node, "memgraph")?);
    Ok(statements)
}

/// Emits Memgraph constraint and index drop statements for a node schema.
pub fn emit_memgraph_drop_node_ddl(node: &NodeSchema) -> Result<Vec<String>> {
    let mut statements = emit_node_drop_constraint_ddl(node, "memgraph", false)?;
    statements.extend(emit_node_drop_index_ddl(node, "memgraph")?);
    Ok(statements)
}

/// Emits Memgraph constraint and index creation statements for a relationship schema.
pub fn emit_memgraph_rel_ddl(rel: &RelationshipSchema) -> Result<Vec<String>> {
    let mut statements = emit_rel_constraint_ddl(rel, "memgraph", false)?;
    statements.extend(emit_rel_index_ddl(rel, "memgraph")?);
    Ok(statements)
}

/// Emits Memgraph constraint and index drop statements for a relationship schema.
pub fn emit_memgraph_drop_rel_ddl(rel: &RelationshipSchema) -> Result<Vec<String>> {
    let mut statements = emit_rel_drop_constraint_ddl(rel, "memgraph", false)?;
    statements.extend(emit_rel_drop_index_ddl(rel, "memgraph")?);
    Ok(statements)
}
