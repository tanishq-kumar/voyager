//! openCypher DDL emitters for Neo4j 5.x and Neo4j Cypher 25 graph types.

use super::{EntityDdlKind, EntityDdlSpec, is_pure_index_field};
use crate::error::Result;
use crate::ident::{self, IdentKind};
use crate::schema::{
    DEFAULT_VECTOR_DIMENSIONS, DdlDialect, IndexType, NodeSchema, RelationshipSchema,
    VectorSimilarity, canonical_fulltext_index_name, canonical_vector_index_name,
};

/// Maps a canonical `FieldType` to the openCypher / Neo4j 5.x property type identifier.
pub fn field_type_to_neo4j(ft: &crate::schema::FieldType) -> &'static str {
    use crate::schema::FieldType;
    match ft {
        FieldType::String => "STRING",
        FieldType::Int64 => "INTEGER",
        FieldType::Float64 => "FLOAT",
        FieldType::Boolean => "BOOLEAN",
        FieldType::DateTime => "DATETIME",
        FieldType::Date => "DATE",
        FieldType::Time => "TIME",
        FieldType::Duration => "DURATION",
        FieldType::Bytes => "ANY",
        FieldType::Point => "POINT",
        FieldType::List(_) => "LIST",
        FieldType::Map => "MAP",
        FieldType::Any => "ANY",
        FieldType::Custom(s) => match s.to_ascii_uppercase().as_str() {
            "STRING" | "STR" | "TEXT" | "VARCHAR" => "STRING",
            "INTEGER" | "INT" | "INT64" | "BIGINT" => "INTEGER",
            "FLOAT" | "FLOAT64" | "DOUBLE" => "FLOAT",
            "BOOLEAN" | "BOOL" => "BOOLEAN",
            "DATETIME" | "TIMESTAMP" => "DATETIME",
            "DATE" => "DATE",
            "TIME" | "LOCAL TIME" | "ZONED TIME" => "TIME",
            "DURATION" | "INTERVAL" => "DURATION",
            "POINT" => "POINT",
            "LIST" | "ARRAY" => "LIST",
            "MAP" | "DICT" => "MAP",
            _ => "ANY",
        },
    }
}

/// Constructs a deterministic openCypher constraint identifier name.
pub fn cypher_constraint_name(label: &str, prop: &str, kind: &str) -> String {
    format!(
        "constraint_{}_{}_{}",
        label.to_ascii_lowercase(),
        prop.to_ascii_lowercase(),
        kind
    )
}

/// Constructs a deterministic openCypher relationship constraint identifier name.
pub fn cypher_rel_constraint_name(rel_type: &str, prop: &str, kind: &str) -> String {
    format!(
        "constraint_rel_{}_{}_{}",
        rel_type.to_ascii_lowercase(),
        prop.to_ascii_lowercase(),
        kind
    )
}

/// Constructs a deterministic openCypher secondary index identifier name.
pub fn cypher_index_name(label: &str, prop: &str) -> String {
    format!(
        "index_{}_{}",
        label.to_ascii_lowercase(),
        prop.to_ascii_lowercase()
    )
}

/// Constructs a deterministic openCypher relationship index identifier name.
pub fn cypher_rel_index_name(rel_type: &str, prop: &str) -> String {
    format!(
        "index_rel_{}_{}",
        rel_type.to_ascii_lowercase(),
        prop.to_ascii_lowercase()
    )
}

fn quote_cypher_object_name(kind: IdentKind, name: &str) -> Result<String> {
    ident::cypher::validate_object_name(kind, name)?;
    ident::cypher::quote_ident(name)
}

fn format_cypher_constraint_stmt(
    q_name: &str,
    pattern: &str,
    var: &str,
    q_prop: &str,
    clause: &str,
    is_drop: bool,
) -> String {
    if is_drop {
        format!("DROP CONSTRAINT {q_name} IF EXISTS")
    } else {
        format!(
            "CREATE CONSTRAINT {q_name} IF NOT EXISTS FOR {pattern} REQUIRE {var}.{q_prop} {clause}"
        )
    }
}

#[cfg(feature = "migrations")]
fn cypher_entity_var_and_pattern(
    entity: crate::schema_ir::EntityKind,
    q_label: &str,
) -> (&'static str, String) {
    match entity {
        crate::schema_ir::EntityKind::Node => ("n", format!("(n:{q_label})")),
        crate::schema_ir::EntityKind::Relationship => ("r", format!("()-[r:{q_label}]-()")),
    }
}

#[cfg(feature = "migrations")]
pub(crate) fn emit_cypher_single_constraint_ddl(
    req: &super::SingleConstraintDdlRequest<'_>,
) -> Result<Vec<String>> {
    use crate::schema_ir::{ConstraintKind, EntityKind};

    let q_label = ident::cypher::quote_ident(req.label_or_type)?;
    let (var, pattern) = cypher_entity_var_and_pattern(req.entity, &q_label);
    let mut stmts = Vec::with_capacity(req.properties.len());
    for prop in req.properties {
        let q_prop = ident::cypher::quote_ident(prop)?;
        let kind_tag = match req.kind {
            ConstraintKind::Unique => "unique",
            ConstraintKind::Exists => "not_null",
            ConstraintKind::Key => "key",
            ConstraintKind::Type => "type",
        };
        let c_name = req
            .name
            .map(str::to_string)
            .unwrap_or_else(|| match req.entity {
                EntityKind::Node => cypher_constraint_name(req.label_or_type, prop, kind_tag),
                EntityKind::Relationship => {
                    cypher_rel_constraint_name(req.label_or_type, prop, kind_tag)
                }
            });
        let q_name = quote_cypher_object_name(IdentKind::Constraint, &c_name)?;
        let clause = match req.kind {
            ConstraintKind::Unique => "IS UNIQUE".to_string(),
            ConstraintKind::Exists => "IS NOT NULL".to_string(),
            ConstraintKind::Key => match req.entity {
                EntityKind::Node => "IS NODE KEY".to_string(),
                EntityKind::Relationship => "IS RELATIONSHIP KEY".to_string(),
            },
            ConstraintKind::Type => {
                let ft = req
                    .property_type
                    .map(crate::schema::FieldType::parse_str)
                    .unwrap_or(crate::schema::FieldType::String);
                format!(":: {}", field_type_to_neo4j(&ft))
            }
        };
        stmts.push(format_cypher_constraint_stmt(
            &q_name,
            &pattern,
            var,
            &q_prop,
            &clause,
            req.is_drop,
        ));
    }
    Ok(stmts)
}

#[cfg(feature = "migrations")]
pub(crate) fn emit_cypher_multi_btree_index_ddl(
    entity: crate::schema_ir::EntityKind,
    owner: &str,
    properties: &[String],
    name: Option<&str>,
    is_drop: bool,
) -> Result<Vec<String>> {
    use crate::schema_ir::EntityKind;

    let q_owner = ident::cypher::quote_ident(owner)?;
    let (var, pattern) = cypher_entity_var_and_pattern(entity, &q_owner);
    let props_slug = properties.join("_");
    let i_name = name.map(str::to_string).unwrap_or_else(|| match entity {
        EntityKind::Node => cypher_index_name(owner, &props_slug),
        EntityKind::Relationship => cypher_rel_index_name(owner, &props_slug),
    });
    let q_name = quote_cypher_object_name(IdentKind::Index, &i_name)?;
    let cols = properties
        .iter()
        .map(|p| Ok(format!("{var}.{}", ident::cypher::quote_ident(p)?)))
        .collect::<Result<Vec<_>>>()?
        .join(", ");
    if is_drop {
        Ok(vec![format!("DROP INDEX {q_name} IF EXISTS")])
    } else {
        Ok(vec![format!(
            "CREATE INDEX {q_name} IF NOT EXISTS FOR {pattern} ON ({cols})"
        )])
    }
}

#[cfg(feature = "migrations")]
pub(crate) fn emit_cypher_named_single_index_ddl(
    entity: crate::schema_ir::EntityKind,
    owner: &str,
    prop: &str,
    parsed_kind: IndexType,
    explicit_name: &str,
    is_drop: bool,
) -> Result<Vec<String>> {
    let q_owner = ident::cypher::quote_ident(owner)?;
    let q_prop = ident::cypher::quote_ident(prop)?;
    let q_idx = quote_cypher_object_name(IdentKind::Index, explicit_name)?;
    if is_drop {
        return Ok(vec![format!("DROP INDEX {q_idx} IF EXISTS")]);
    }
    let (var, pattern) = cypher_entity_var_and_pattern(entity, &q_owner);
    let kw = match parsed_kind {
        IndexType::Text => "TEXT INDEX",
        IndexType::Point => "POINT INDEX",
        _ => "INDEX",
    };
    Ok(vec![format!(
        "CREATE {kw} {q_idx} IF NOT EXISTS FOR {pattern} ON ({var}.{q_prop})"
    )])
}

fn emit_cypher_field_index(
    spec: &EntityDdlSpec<'_>,
    q_label: &str,
    field: &crate::schema::FieldDescriptor,
) -> Result<String> {
    let db_name = &field.name;
    let q_prop = ident::cypher::quote_ident(db_name)?;
    let var = spec.cypher_var();
    let pattern = spec.cypher_pattern(q_label);
    let i_name = field
        .vector_config
        .as_ref()
        .and_then(|vc| vc.index_name.clone())
        .unwrap_or_else(|| {
            if field.index_type == Some(IndexType::Vector) {
                canonical_vector_index_name(spec.label_or_type, db_name, DdlDialect::Cypher)
            } else {
                spec.cypher_index_name(db_name)
            }
        });
    let index_name = quote_cypher_object_name(IdentKind::Index, &i_name)?;
    match field.index_type {
        Some(IndexType::Text) if spec.is_node() => Ok(format!(
            "CREATE TEXT INDEX {index_name} IF NOT EXISTS FOR {pattern} ON ({var}.{q_prop})"
        )),
        Some(IndexType::Point) if spec.is_node() => Ok(format!(
            "CREATE POINT INDEX {index_name} IF NOT EXISTS FOR {pattern} ON ({var}.{q_prop})"
        )),
        Some(IndexType::Vector) => {
            let (dims, sim) = if let Some(ref vc) = field.vector_config {
                (vc.dimensions, vc.similarity.metric_for(DdlDialect::Cypher))
            } else {
                (
                    DEFAULT_VECTOR_DIMENSIONS,
                    VectorSimilarity::Cosine.metric_for(DdlDialect::Cypher),
                )
            };
            Ok(format!(
                "CREATE VECTOR INDEX {index_name} IF NOT EXISTS FOR {pattern} ON ({var}.{q_prop}) OPTIONS {{indexConfig: {{`vector.dimensions`: {dims}, `vector.similarity_function`: '{sim}'}}}}"
            ))
        }
        _ => Ok(format!(
            "CREATE INDEX {index_name} IF NOT EXISTS FOR {pattern} ON ({var}.{q_prop})"
        )),
    }
}

fn emit_cypher_fulltext_index(
    spec: &EntityDdlSpec<'_>,
    q_label: &str,
    ft: &crate::schema::FullTextIndexConfig,
) -> Result<String> {
    let var = spec.cypher_var();
    let pattern = spec.cypher_pattern(q_label);
    let i_name = if ft.name.is_empty() {
        canonical_fulltext_index_name(spec.label_or_type, &ft.properties, DdlDialect::Cypher)
    } else {
        ft.name.clone()
    };
    let index_name = quote_cypher_object_name(IdentKind::Index, &i_name)?;
    let props_str = ft
        .properties
        .iter()
        .map(|p| Ok(format!("{var}.{}", ident::cypher::quote_ident(p)?)))
        .collect::<Result<Vec<_>>>()?
        .join(", ");
    if let Some(ref analyzer) = ft.analyzer {
        ident::cypher::validate_analyzer(analyzer)?;
        let analyzer_lit = ident::cypher::quote_string_literal(analyzer)?;
        Ok(format!(
            "CREATE FULLTEXT INDEX {index_name} IF NOT EXISTS FOR {pattern} ON EACH [{props_str}] OPTIONS {{indexConfig: {{`fulltext.analyzer`: {analyzer_lit}}}}}"
        ))
    } else {
        Ok(format!(
            "CREATE FULLTEXT INDEX {index_name} IF NOT EXISTS FOR {pattern} ON EACH [{props_str}]"
        ))
    }
}

fn emit_cypher_entity_ddl(
    spec: &EntityDdlSpec<'_>,
    include_type_constraints: bool,
) -> Result<Vec<String>> {
    let mut statements = Vec::new();
    let q_label = ident::cypher::quote_ident(spec.label_or_type)?;
    let var = spec.cypher_var();
    let pattern = spec.cypher_pattern(&q_label);

    for field in spec.fields.values() {
        let db_name = &field.name;
        let q_prop = ident::cypher::quote_ident(db_name)?;

        // Unique / Primary Key constraint. Emitted before the NOT NULL/existence
        // constraint so Neo4j Community still gets uniqueness when the
        // Enterprise-only existence statement is rejected.
        if field.unique || field.primary_key {
            let c_name = spec.cypher_constraint_name(db_name, "unique");
            let q_name = quote_cypher_object_name(IdentKind::Constraint, &c_name)?;
            statements.push(format!(
                "CREATE CONSTRAINT {q_name} IF NOT EXISTS FOR {pattern} REQUIRE {var}.{q_prop} IS UNIQUE"
            ));
        }

        // Property existence (NOT NULL) constraint. Only primary keys and
        // explicitly non-nullable fields emit it; inference is declarative-only
        // because Neo4j Community rejects this Enterprise-only constraint.
        if field.emits_existence_constraint() {
            let c_name = spec.cypher_constraint_name(db_name, "not_null");
            let q_name = quote_cypher_object_name(IdentKind::Constraint, &c_name)?;
            statements.push(format!(
                "CREATE CONSTRAINT {q_name} IF NOT EXISTS FOR {pattern} REQUIRE {var}.{q_prop} IS NOT NULL"
            ));
        }

        if is_pure_index_field(field) {
            statements.push(emit_cypher_field_index(spec, &q_label, field)?);
        }

        if include_type_constraints {
            let neo4j_type = field_type_to_neo4j(&field.field_type);
            let t_name = spec.cypher_constraint_name(db_name, "type");
            let q_name = quote_cypher_object_name(IdentKind::Constraint, &t_name)?;
            statements.push(format!(
                "CREATE CONSTRAINT {q_name} IF NOT EXISTS FOR {pattern} REQUIRE {var}.{q_prop} :: {neo4j_type}"
            ));
        }
    }

    for ft in spec.fulltext_indexes {
        statements.push(emit_cypher_fulltext_index(spec, &q_label, ft)?);
    }

    Ok(statements)
}

fn emit_cypher_drop_entity_ddl(
    spec: &EntityDdlSpec<'_>,
    include_type_constraints: bool,
) -> Result<Vec<String>> {
    let mut statements = Vec::new();
    let _ = ident::cypher::quote_ident(spec.label_or_type)?;

    for field in spec.fields.values() {
        let db_name = &field.name;
        let _ = ident::cypher::quote_ident(db_name)?;
        // Mirror creation order: DROP UNIQUE before DROP NOT NULL. Both use
        // IF EXISTS, so dropping a constraint that was never created is safe.
        if field.unique || field.primary_key {
            let c_name = spec.cypher_constraint_name(db_name, "unique");
            let q_name = quote_cypher_object_name(IdentKind::Constraint, &c_name)?;
            statements.push(format!("DROP CONSTRAINT {q_name} IF EXISTS"));
        }
        if field.emits_existence_constraint() {
            let c_name = spec.cypher_constraint_name(db_name, "not_null");
            let q_name = quote_cypher_object_name(IdentKind::Constraint, &c_name)?;
            statements.push(format!("DROP CONSTRAINT {q_name} IF EXISTS"));
        }
        let drop_index = if spec.kind == EntityDdlKind::Node {
            field.indexed
        } else {
            is_pure_index_field(field)
        };
        if drop_index {
            let i_name = field
                .vector_config
                .as_ref()
                .and_then(|vc| vc.index_name.clone())
                .unwrap_or_else(|| {
                    if field.index_type == Some(IndexType::Vector) {
                        canonical_vector_index_name(spec.label_or_type, db_name, DdlDialect::Cypher)
                    } else {
                        spec.cypher_index_name(db_name)
                    }
                });
            let q_name = quote_cypher_object_name(IdentKind::Index, &i_name)?;
            statements.push(format!("DROP INDEX {q_name} IF EXISTS"));
        }
        if include_type_constraints {
            let t_name = spec.cypher_constraint_name(db_name, "type");
            let q_name = quote_cypher_object_name(IdentKind::Constraint, &t_name)?;
            statements.push(format!("DROP CONSTRAINT {q_name} IF EXISTS"));
        }
    }

    for ft in spec.fulltext_indexes {
        let i_name = if ft.name.is_empty() {
            canonical_fulltext_index_name(spec.label_or_type, &ft.properties, DdlDialect::Cypher)
        } else {
            ft.name.clone()
        };
        let q_name = quote_cypher_object_name(IdentKind::Index, &i_name)?;
        statements.push(format!("DROP INDEX {q_name} IF EXISTS"));
    }

    Ok(statements)
}

pub(crate) fn emit_cypher_entity_index_ddl(
    spec: &EntityDdlSpec<'_>,
    is_drop: bool,
) -> Result<Vec<String>> {
    let q_label = ident::cypher::quote_ident(spec.label_or_type)?;
    let mut statements = Vec::new();
    for field in spec.fields.values() {
        if is_pure_index_field(field) {
            if is_drop {
                let i_name = field
                    .vector_config
                    .as_ref()
                    .and_then(|vc| vc.index_name.clone())
                    .unwrap_or_else(|| {
                        if field.index_type == Some(IndexType::Vector) {
                            canonical_vector_index_name(
                                spec.label_or_type,
                                &field.name,
                                DdlDialect::Cypher,
                            )
                        } else {
                            spec.cypher_index_name(&field.name)
                        }
                    });
                let q_name = quote_cypher_object_name(IdentKind::Index, &i_name)?;
                statements.push(format!("DROP INDEX {q_name} IF EXISTS"));
            } else {
                statements.push(emit_cypher_field_index(spec, &q_label, field)?);
            }
        }
    }
    for ft in spec.fulltext_indexes {
        if is_drop {
            let i_name = if ft.name.is_empty() {
                canonical_fulltext_index_name(
                    spec.label_or_type,
                    &ft.properties,
                    DdlDialect::Cypher,
                )
            } else {
                ft.name.clone()
            };
            let q_name = quote_cypher_object_name(IdentKind::Index, &i_name)?;
            statements.push(format!("DROP INDEX {q_name} IF EXISTS"));
        } else {
            statements.push(emit_cypher_fulltext_index(spec, &q_label, ft)?);
        }
    }
    Ok(statements)
}

pub(crate) fn emit_cypher_entity_constraint_ddl(
    spec: &EntityDdlSpec<'_>,
    include_type_constraints: bool,
    is_drop: bool,
) -> Result<Vec<String>> {
    let q_label = ident::cypher::quote_ident(spec.label_or_type)?;
    let var = spec.cypher_var();
    let pattern = spec.cypher_pattern(&q_label);
    let mut statements = Vec::new();
    for field in spec.fields.values() {
        let db_name = &field.name;
        let q_prop = ident::cypher::quote_ident(db_name)?;
        if field.unique || field.primary_key {
            let c_name = spec.cypher_constraint_name(db_name, "unique");
            let q_name = quote_cypher_object_name(IdentKind::Constraint, &c_name)?;
            statements.push(format_cypher_constraint_stmt(
                &q_name,
                &pattern,
                var,
                &q_prop,
                "IS UNIQUE",
                is_drop,
            ));
        }
        if field.emits_existence_constraint() {
            let c_name = spec.cypher_constraint_name(db_name, "not_null");
            let q_name = quote_cypher_object_name(IdentKind::Constraint, &c_name)?;
            statements.push(format_cypher_constraint_stmt(
                &q_name,
                &pattern,
                var,
                &q_prop,
                "IS NOT NULL",
                is_drop,
            ));
        }
        if include_type_constraints {
            let t_name = spec.cypher_constraint_name(db_name, "type");
            let q_name = quote_cypher_object_name(IdentKind::Constraint, &t_name)?;
            let neo4j_type = field_type_to_neo4j(&field.field_type);
            let clause = format!(":: {neo4j_type}");
            statements.push(format_cypher_constraint_stmt(
                &q_name, &pattern, var, &q_prop, &clause, is_drop,
            ));
        }
    }
    Ok(statements)
}

/// Emits openCypher constraint and index creation statements for a node schema.
pub fn emit_cypher_node_ddl(
    node: &NodeSchema,
    include_type_constraints: bool,
) -> Result<Vec<String>> {
    emit_cypher_entity_ddl(&EntityDdlSpec::from_node(node), include_type_constraints)
}

/// Emits openCypher constraint and index statements for a relationship schema.
pub fn emit_cypher_rel_ddl(
    rel: &RelationshipSchema,
    include_type_constraints: bool,
) -> Result<Vec<String>> {
    emit_cypher_entity_ddl(&EntityDdlSpec::from_rel(rel), include_type_constraints)
}

/// Emits openCypher DROP statements for a node schema.
pub fn emit_cypher_drop_node_ddl(
    node: &NodeSchema,
    include_type_constraints: bool,
) -> Result<Vec<String>> {
    emit_cypher_drop_entity_ddl(&EntityDdlSpec::from_node(node), include_type_constraints)
}

/// Emits openCypher DROP statements for a relationship schema.
pub fn emit_cypher_drop_rel_ddl(
    rel: &RelationshipSchema,
    include_type_constraints: bool,
) -> Result<Vec<String>> {
    emit_cypher_drop_entity_ddl(&EntityDdlSpec::from_rel(rel), include_type_constraints)
}

// ---------------------------------------------------------------------------
// Neo4j Cypher 25 Graph Types Emitter (ALTER CURRENT GRAPH TYPE SET)
// ---------------------------------------------------------------------------

fn cypher25_prop_defs<'a>(
    fields: impl Iterator<Item = &'a crate::schema::FieldDescriptor>,
) -> Result<String> {
    let mut prop_defs = Vec::new();
    for field in fields {
        let q_prop = ident::cypher::quote_ident(&field.name)?;
        let neo4j_type = field_type_to_neo4j(&field.field_type);
        let constraint_suffix = if field.primary_key {
            " IS KEY".to_string()
        } else {
            let mut s = String::new();
            if !field.nullable {
                s.push_str(" NOT NULL");
            }
            if field.unique {
                s.push_str(" IS UNIQUE");
            }
            s
        };
        prop_defs.push(format!("{q_prop} :: {neo4j_type}{constraint_suffix}"));
    }
    if prop_defs.is_empty() {
        Ok(String::new())
    } else {
        Ok(format!(" {{{}}}", prop_defs.join(", ")))
    }
}

/// Emits Neo4j Cypher 25 `ALTER CURRENT GRAPH TYPE SET { ... }` declarative schema statement.
pub fn emit_cypher25_graph_type_ddl(
    nodes: &[&NodeSchema],
    relationships: &[&RelationshipSchema],
) -> Result<String> {
    let mut elements = Vec::new();

    for node in nodes {
        let q_label = ident::cypher::quote_ident(node.primary_label())?;
        let implied = node
            .labels
            .iter()
            .skip(1)
            .map(|s| ident::cypher::quote_ident(s))
            .collect::<Result<Vec<_>>>()?;
        let implied_str = if implied.is_empty() {
            String::new()
        } else {
            format!(":{}", implied.join("&"))
        };
        let props_str = cypher25_prop_defs(node.fields.values())?;

        if implied_str.is_empty() {
            if props_str.is_empty() {
                elements.push(format!("    (:{q_label})"));
            } else {
                elements.push(format!("    (:{q_label} =>{props_str})"));
            }
        } else {
            elements.push(format!("    (:{q_label} => {implied_str}{props_str})"));
        }
    }

    for rel in relationships {
        let q_type = ident::cypher::quote_ident(&rel.type_name)?;
        let props_str = cypher25_prop_defs(rel.fields.values())?;

        let src_label = rel.source_labels.first().map(|s| s.as_str());
        let tgt_label = rel.target_labels.first().map(|s| s.as_str());

        let src_pattern = match src_label {
            Some(s) if !s.is_empty() => format!("(:{})", ident::cypher::quote_ident(s)?),
            _ => "()".to_string(),
        };
        let tgt_pattern = match tgt_label {
            Some(s) if !s.is_empty() => format!("(:{})", ident::cypher::quote_ident(s)?),
            _ => "()".to_string(),
        };

        if props_str.is_empty() {
            elements.push(format!("    {src_pattern}-[:{q_type}]->{tgt_pattern}"));
        } else {
            elements.push(format!(
                "    {src_pattern}-[:{q_type} =>{props_str}]->{tgt_pattern}"
            ));
        }
    }

    let body = elements.join(",\n");
    Ok(format!("ALTER CURRENT GRAPH TYPE SET {{\n{body}\n}}"))
}

/// Emits Neo4j Cypher 25 `ALTER CURRENT GRAPH TYPE SET {}` to reset the graph type.
pub fn emit_cypher25_drop_graph_type_ddl() -> String {
    "ALTER CURRENT GRAPH TYPE SET {}".to_string()
}
