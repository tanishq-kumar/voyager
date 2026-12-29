//! ISO GQL graph-type DDL emitters.

use crate::error::Result;
use crate::ident;
use crate::schema::{FieldType, NodeSchema, RelationshipSchema};

/// Maps a canonical `FieldType` to the ISO GQL standard type name.
pub fn field_type_to_gql(ft: &FieldType) -> &'static str {
    match ft {
        FieldType::String => "STRING",
        FieldType::Int64 => "INTEGER",
        FieldType::Float64 => "FLOAT",
        FieldType::Boolean => "BOOLEAN",
        FieldType::DateTime => "DATETIME",
        FieldType::Date => "DATE",
        FieldType::Time => "TIME",
        FieldType::Duration => "DURATION",
        FieldType::Bytes => "BYTES",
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
            "BYTES" | "BYTEA" | "BLOB" => "BYTES",
            "POINT" => "POINT",
            "LIST" | "ARRAY" => "LIST",
            _ => "ANY",
        },
    }
}

/// Emits an ISO GQL `CREATE GRAPH TYPE <name> AS { ... }` DDL definition.
pub fn emit_gql_graph_type_ddl(
    graph_type_name: &str,
    nodes: &[&NodeSchema],
    relationships: &[&RelationshipSchema],
) -> Result<String> {
    let q_graph_type = ident::iso_gql::quote_ident(graph_type_name)?;
    let mut elements = Vec::new();

    for node in nodes {
        let q_label = ident::iso_gql::quote_ident(node.primary_label())?;
        let mut prop_defs = Vec::new();
        for field in node.fields.values() {
            let q_prop = ident::iso_gql::quote_ident(&field.name)?;
            let gql_type = field_type_to_gql(&field.field_type);
            let not_null = if !field.nullable || field.primary_key {
                " NOT NULL"
            } else {
                ""
            };
            prop_defs.push(format!("{q_prop} {gql_type}{not_null}"));
        }
        let props_str = if prop_defs.is_empty() {
            String::new()
        } else {
            format!(" ({})", prop_defs.join(", "))
        };
        let key_str = if let Some(ref pk) = node.primary_key {
            format!(" KEY ({})", ident::iso_gql::quote_ident(pk)?)
        } else {
            String::new()
        };
        elements.push(format!("    NODE {q_label}{props_str}{key_str}"));
    }

    for rel in relationships {
        let q_type = ident::iso_gql::quote_ident(&rel.type_name)?;
        let mut prop_defs = Vec::new();
        for field in rel.fields.values() {
            let q_prop = ident::iso_gql::quote_ident(&field.name)?;
            let gql_type = field_type_to_gql(&field.field_type);
            let not_null = if !field.nullable || field.primary_key {
                " NOT NULL"
            } else {
                ""
            };
            prop_defs.push(format!("{q_prop} {gql_type}{not_null}"));
        }
        let props_str = if prop_defs.is_empty() {
            String::new()
        } else {
            format!(" ({})", prop_defs.join(", "))
        };

        let src_label = rel.source_labels.first().map(|s| s.as_str());
        let tgt_label = rel.target_labels.first().map(|s| s.as_str());
        let connecting_str = match (src_label, tgt_label) {
            (Some(s), Some(t)) if !s.is_empty() && !t.is_empty() => {
                format!(
                    " CONNECTING ({} TO {})",
                    ident::iso_gql::quote_ident(s)?,
                    ident::iso_gql::quote_ident(t)?
                )
            }
            _ => String::new(),
        };

        elements.push(format!("    EDGE {q_type}{connecting_str}{props_str}"));
    }

    let body = elements.join(",\n");
    Ok(format!(
        "CREATE GRAPH TYPE {q_graph_type} AS {{\n{body}\n}}"
    ))
}

/// Emits an experimental `ALTER CURRENT GRAPH TYPE ADD NODE TYPE` DDL statement.
pub fn emit_gql_alter_node_ddl(node: &NodeSchema) -> Result<String> {
    let q_label = ident::iso_gql::quote_ident(node.primary_label())?;
    let mut prop_defs = Vec::new();

    for field in node.fields.values() {
        let q_prop = ident::iso_gql::quote_ident(&field.name)?;
        let gql_type = field_type_to_gql(&field.field_type);
        let optional_marker = if field.primary_key || field.unique || !field.nullable {
            ""
        } else {
            "?"
        };
        prop_defs.push(format!("{q_prop} :: {gql_type}{optional_marker}"));
    }

    let props_str = if prop_defs.is_empty() {
        String::new()
    } else {
        format!(" {{{}}}", prop_defs.join(", "))
    };

    Ok(format!(
        "ALTER CURRENT GRAPH TYPE ADD NODE TYPE (:{q_label}{props_str})"
    ))
}

/// Emits an experimental `ALTER CURRENT GRAPH TYPE ADD RELATIONSHIP TYPE` DDL statement.
pub fn emit_gql_alter_rel_ddl(
    rel: &RelationshipSchema,
    source_label: Option<&str>,
    target_label: Option<&str>,
) -> Result<String> {
    let q_type = ident::iso_gql::quote_ident(&rel.type_name)?;
    let mut prop_defs = Vec::new();

    for field in rel.fields.values() {
        let q_prop = ident::iso_gql::quote_ident(&field.name)?;
        let gql_type = field_type_to_gql(&field.field_type);
        prop_defs.push(format!("{q_prop} :: {gql_type}"));
    }

    let props_str = if prop_defs.is_empty() {
        String::new()
    } else {
        format!(" {{{}}}", prop_defs.join(", "))
    };

    let src_label = source_label.or_else(|| rel.source_labels.first().map(|s| s.as_str()));
    let tgt_label = target_label.or_else(|| rel.target_labels.first().map(|s| s.as_str()));

    let src_pattern = match src_label {
        Some(s) if !s.is_empty() => format!("(:{})", ident::iso_gql::quote_ident(s)?),
        _ => "()".to_string(),
    };
    let tgt_pattern = match tgt_label {
        Some(s) if !s.is_empty() => format!("(:{})", ident::iso_gql::quote_ident(s)?),
        _ => "()".to_string(),
    };

    Ok(format!(
        "ALTER CURRENT GRAPH TYPE ADD RELATIONSHIP TYPE {src_pattern}-[:{q_type}{props_str}]->{tgt_pattern}"
    ))
}

/// Emits an ISO GQL `DROP GRAPH TYPE` DDL statement.
pub fn emit_gql_drop_graph_type_ddl(graph_type_name: &str) -> Result<String> {
    let q_graph_type = ident::iso_gql::quote_ident(graph_type_name)?;
    Ok(format!("DROP GRAPH TYPE {q_graph_type} IF EXISTS"))
}
