//! Multi-Dialect DDL Migration Emitters for Voyager OGM.
//!
//! Generates deterministic, standard-compliant schema migration statements
//! across openCypher (Neo4j / Memgraph), ISO GQL, and SQL:2023 PGQ / DuckPGQ
//! directly from native `SchemaRegistry` metadata.

use crate::emitters::age::{DEFAULT_AGE_GRAPH, is_valid_age_graph_name};
use crate::error::{Error, Result};
use crate::schema::{
    DEFAULT_MEMGRAPH_VECTOR_CAPACITY, DEFAULT_VECTOR_DIMENSIONS, FieldDescriptor, FieldType,
    IndexType, NodeSchema, RelationshipSchema, VectorSimilarity, canonical_fulltext_index_name,
    canonical_vector_index_name,
};

/// Maps a canonical `FieldType` to the openCypher / Neo4j 5.x property type identifier.
pub fn field_type_to_neo4j(ft: &FieldType) -> &'static str {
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

/// Maps a `FieldType::List` inner element type to its PostgreSQL column type
/// (`<TYPE>[]` for scalars and supported custom types, `JSONB` for nested lists/maps).
/// Returns `None` only when `inner` is an unsupported `FieldType::Custom` for PostgreSQL.
fn postgres_list_type(inner: &FieldType) -> Option<&'static str> {
    match inner {
        FieldType::String | FieldType::Any => Some("TEXT[]"),
        FieldType::Int64 => Some("BIGINT[]"),
        FieldType::Float64 => Some("DOUBLE PRECISION[]"),
        FieldType::Boolean => Some("BOOLEAN[]"),
        FieldType::Date => Some("DATE[]"),
        FieldType::Time => Some("TIME WITHOUT TIME ZONE[]"),
        FieldType::DateTime => Some("TIMESTAMP WITH TIME ZONE[]"),
        FieldType::Duration => Some("INTERVAL[]"),
        FieldType::Bytes => Some("BYTEA[]"),
        FieldType::Point => Some("POINT[]"),
        FieldType::Map | FieldType::List(_) => Some("JSONB"),
        FieldType::Custom(custom) => match FieldType::parse_str(custom) {
            FieldType::Custom(upper) => match upper.as_str() {
                "INT8" => Some("BIGINT[]"),
                "SMALLINT" | "INT2" | "INT4" => Some("INTEGER[]"),
                "FLOAT8" => Some("DOUBLE PRECISION[]"),
                "FLOAT4" => Some("REAL[]"),
                "TIMESTAMPTZ" => Some("TIMESTAMP WITH TIME ZONE[]"),
                "TIME" | "TIMETZ" => Some("TIME WITHOUT TIME ZONE[]"),
                "DECIMAL" | "NUMERIC" => Some("NUMERIC[]"),
                "BYTES" | "BYTEA" | "BLOB" => Some("BYTEA[]"),
                "JSON" | "JSONB" => Some("JSONB[]"),
                "POINT" => Some("POINT[]"),
                _ => None,
            },
            FieldType::Map => Some("JSONB[]"),
            FieldType::List(_) => Some("TEXT[][]"),
            parsed => postgres_list_type(&parsed),
        },
    }
}

/// Maps a canonical `FieldType` to standard SQL / SQL:2023 PGQ data types.
pub fn field_type_to_pgq(ft: &FieldType) -> &'static str {
    match ft {
        FieldType::String => "VARCHAR",
        FieldType::Int64 => "BIGINT",
        FieldType::Float64 => "DOUBLE PRECISION",
        FieldType::Boolean => "BOOLEAN",
        FieldType::DateTime => "TIMESTAMP WITH TIME ZONE",
        FieldType::Date => "DATE",
        FieldType::Time => "TIME WITHOUT TIME ZONE",
        FieldType::Duration => "INTERVAL",
        FieldType::Bytes => "BYTEA",
        FieldType::Point => "POINT",
        FieldType::List(inner) => postgres_list_type(inner).unwrap_or("TEXT[]"),
        FieldType::Map => "JSON",
        FieldType::Any => "VARCHAR",
        FieldType::Custom(s) => match s.trim().to_ascii_uppercase().as_str() {
            "STRING" | "STR" | "TEXT" | "VARCHAR" => "VARCHAR",
            "INTEGER" | "INT" | "INT64" | "BIGINT" => "BIGINT",
            "FLOAT" | "FLOAT64" | "DOUBLE" => "DOUBLE PRECISION",
            "BOOLEAN" | "BOOL" => "BOOLEAN",
            "DATETIME" | "TIMESTAMP" => "TIMESTAMP WITH TIME ZONE",
            "DATE" => "DATE",
            "TIME" | "TIMETZ" => "TIME WITHOUT TIME ZONE",
            "DURATION" | "INTERVAL" => "INTERVAL",
            "BYTES" | "BYTEA" | "BLOB" => "BYTEA",
            "POINT" => "POINT",
            "LIST" | "ARRAY" => "TEXT[]",
            "MAP" | "JSON" | "JSONB" => "JSON",
            _ => "VARCHAR",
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

// ---------------------------------------------------------------------------
// openCypher DDL Emitter (Neo4j)
// ---------------------------------------------------------------------------

/// Emits openCypher constraint and index creation statements for a node schema.
pub fn emit_cypher_node_ddl(node: &NodeSchema, include_type_constraints: bool) -> Vec<String> {
    let mut statements = Vec::new();
    let primary_label = node.primary_label();
    let label = escape_cypher_ident(primary_label);

    for field in node.fields.values() {
        let db_name = &field.name;
        let prop = escape_cypher_ident(db_name);

        // Unique / Primary Key constraint. Emitted before the NOT NULL/existence
        // constraint so Neo4j Community still gets uniqueness when the
        // Enterprise-only existence statement is rejected.
        if field.unique || field.primary_key {
            let c_name = cypher_constraint_name(primary_label, db_name, "unique");
            statements.push(format!(
                "CREATE CONSTRAINT {} IF NOT EXISTS FOR (n:{label}) REQUIRE n.{prop} IS UNIQUE",
                escape_cypher_ident(&c_name)
            ));
        }

        // Property existence (NOT NULL) constraint. Only primary keys and
        // explicitly non-nullable fields emit it; inference is declarative-only
        // because Neo4j Community rejects this Enterprise-only constraint.
        if field.emits_existence_constraint() {
            let c_name = cypher_constraint_name(primary_label, db_name, "not_null");
            statements.push(format!(
                "CREATE CONSTRAINT {} IF NOT EXISTS FOR (n:{label}) REQUIRE n.{prop} IS NOT NULL",
                escape_cypher_ident(&c_name)
            ));
        }

        // Secondary index (only if not already protected by unique constraint)
        if field.indexed && !field.unique && !field.primary_key {
            let i_name = field
                .vector_config
                .as_ref()
                .and_then(|vc| vc.index_name.clone())
                .unwrap_or_else(|| {
                    if field.index_type == Some(IndexType::Vector) {
                        canonical_vector_index_name(primary_label, db_name, DdlDialect::Cypher)
                    } else {
                        cypher_index_name(primary_label, db_name)
                    }
                });
            let index_name = escape_cypher_ident(&i_name);
            match field.index_type {
                Some(IndexType::Text) => {
                    statements.push(format!(
                        "CREATE TEXT INDEX {index_name} IF NOT EXISTS FOR (n:{label}) ON (n.{prop})"
                    ));
                }
                Some(IndexType::Point) => {
                    statements.push(format!(
                        "CREATE POINT INDEX {index_name} IF NOT EXISTS FOR (n:{label}) ON (n.{prop})"
                    ));
                }
                Some(IndexType::Vector) => {
                    let (dims, sim) = if let Some(ref vc) = field.vector_config {
                        (vc.dimensions, vc.similarity.metric_for(DdlDialect::Cypher))
                    } else {
                        (
                            DEFAULT_VECTOR_DIMENSIONS,
                            VectorSimilarity::Cosine.metric_for(DdlDialect::Cypher),
                        )
                    };
                    statements.push(format!(
                        "CREATE VECTOR INDEX {index_name} IF NOT EXISTS FOR (n:{label}) ON (n.{prop}) OPTIONS {{indexConfig: {{`vector.dimensions`: {dims}, `vector.similarity_function`: '{sim}'}}}}"
                    ));
                }
                _ => {
                    statements.push(format!(
                        "CREATE INDEX {index_name} IF NOT EXISTS FOR (n:{label}) ON (n.{prop})"
                    ));
                }
            }
        }

        // Neo4j 5.x Property Type Constraints (Graph Types)
        if include_type_constraints {
            let neo4j_type = field_type_to_neo4j(&field.field_type);
            let t_name = cypher_constraint_name(primary_label, db_name, "type");
            statements.push(format!(
                "CREATE CONSTRAINT {} IF NOT EXISTS FOR (n:{label}) REQUIRE n.{prop} :: {neo4j_type}",
                escape_cypher_ident(&t_name)
            ));
        }
    }

    for ft in &node.fulltext_indexes {
        let i_name = if ft.name.is_empty() {
            canonical_fulltext_index_name(primary_label, &ft.properties, DdlDialect::Cypher)
        } else {
            ft.name.clone()
        };
        let props_str = ft
            .properties
            .iter()
            .map(|p| format!("n.{}", escape_cypher_ident(p)))
            .collect::<Vec<_>>()
            .join(", ");
        let index_name = escape_cypher_ident(&i_name);
        if let Some(ref analyzer) = ft.analyzer {
            statements.push(format!(
                "CREATE FULLTEXT INDEX {index_name} IF NOT EXISTS FOR (n:{label}) ON EACH [{props_str}] OPTIONS {{indexConfig: {{`fulltext.analyzer`: '{analyzer}'}}}}"
            ));
        } else {
            statements.push(format!(
                "CREATE FULLTEXT INDEX {index_name} IF NOT EXISTS FOR (n:{label}) ON EACH [{props_str}]"
            ));
        }
    }

    statements
}

/// Emits openCypher constraint and index statements for a relationship schema.
pub fn emit_cypher_rel_ddl(
    rel: &RelationshipSchema,
    include_type_constraints: bool,
) -> Vec<String> {
    let mut statements = Vec::new();
    let type_name = &rel.type_name;
    let label = escape_cypher_ident(type_name);

    for field in rel.fields.values() {
        let db_name = &field.name;
        let prop = escape_cypher_ident(db_name);

        // Unique / Primary Key constraint. Emitted before the NOT NULL/existence
        // constraint so Neo4j Community still gets uniqueness when the
        // Enterprise-only existence statement is rejected.
        if field.unique || field.primary_key {
            let c_name = cypher_rel_constraint_name(type_name, db_name, "unique");
            statements.push(format!(
                "CREATE CONSTRAINT {} IF NOT EXISTS FOR ()-[r:{label}]-() REQUIRE r.{prop} IS UNIQUE",
                escape_cypher_ident(&c_name)
            ));
        }

        // Property existence (NOT NULL) constraint. Only primary keys and
        // explicitly non-nullable fields emit it; inference is declarative-only
        // because Neo4j Community rejects this Enterprise-only constraint.
        if field.emits_existence_constraint() {
            let c_name = cypher_rel_constraint_name(type_name, db_name, "not_null");
            statements.push(format!(
                "CREATE CONSTRAINT {} IF NOT EXISTS FOR ()-[r:{label}]-() REQUIRE r.{prop} IS NOT NULL",
                escape_cypher_ident(&c_name)
            ));
        }

        // Secondary index (only if not already protected by unique constraint)
        if field.indexed && !field.primary_key && !field.unique {
            let i_name = field
                .vector_config
                .as_ref()
                .and_then(|vc| vc.index_name.clone())
                .unwrap_or_else(|| {
                    if field.index_type == Some(IndexType::Vector) {
                        canonical_vector_index_name(type_name, db_name, DdlDialect::Cypher)
                    } else {
                        cypher_rel_index_name(type_name, db_name)
                    }
                });
            let index_name = escape_cypher_ident(&i_name);
            if field.index_type == Some(IndexType::Vector) {
                let (dims, sim) = if let Some(ref vc) = field.vector_config {
                    (vc.dimensions, vc.similarity.metric_for(DdlDialect::Cypher))
                } else {
                    (
                        DEFAULT_VECTOR_DIMENSIONS,
                        VectorSimilarity::Cosine.metric_for(DdlDialect::Cypher),
                    )
                };
                statements.push(format!(
                    "CREATE VECTOR INDEX {index_name} IF NOT EXISTS FOR ()-[r:{label}]-() ON (r.{prop}) OPTIONS {{indexConfig: {{`vector.dimensions`: {dims}, `vector.similarity_function`: '{sim}'}}}}"
                ));
            } else {
                statements.push(format!(
                    "CREATE INDEX {index_name} IF NOT EXISTS FOR ()-[r:{label}]-() ON (r.{prop})"
                ));
            }
        }

        if include_type_constraints {
            let neo4j_type = field_type_to_neo4j(&field.field_type);
            let t_name = cypher_rel_constraint_name(type_name, db_name, "type");
            statements.push(format!(
                "CREATE CONSTRAINT {} IF NOT EXISTS FOR ()-[r:{label}]-() REQUIRE r.{prop} :: {neo4j_type}",
                escape_cypher_ident(&t_name)
            ));
        }
    }

    for ft in &rel.fulltext_indexes {
        let i_name = if ft.name.is_empty() {
            canonical_fulltext_index_name(type_name, &ft.properties, DdlDialect::Cypher)
        } else {
            ft.name.clone()
        };
        let props_str = ft
            .properties
            .iter()
            .map(|p| format!("r.{}", escape_cypher_ident(p)))
            .collect::<Vec<_>>()
            .join(", ");
        let index_name = escape_cypher_ident(&i_name);
        if let Some(ref analyzer) = ft.analyzer {
            statements.push(format!(
                "CREATE FULLTEXT INDEX {index_name} IF NOT EXISTS FOR ()-[r:{label}]-() ON EACH [{props_str}] OPTIONS {{indexConfig: {{`fulltext.analyzer`: '{analyzer}'}}}}"
            ));
        } else {
            statements.push(format!(
                "CREATE FULLTEXT INDEX {index_name} IF NOT EXISTS FOR ()-[r:{label}]-() ON EACH [{props_str}]"
            ));
        }
    }

    statements
}

/// Emits openCypher DROP statements for a node schema.
pub fn emit_cypher_drop_node_ddl(node: &NodeSchema, include_type_constraints: bool) -> Vec<String> {
    let mut statements = Vec::new();
    let primary_label = node.primary_label();

    for field in node.fields.values() {
        let db_name = &field.name;
        // Mirror creation order: DROP UNIQUE before DROP NOT NULL. Both use
        // IF EXISTS, so dropping a constraint that was never created is safe.
        if field.unique || field.primary_key {
            let c_name = cypher_constraint_name(primary_label, db_name, "unique");
            statements.push(format!(
                "DROP CONSTRAINT {} IF EXISTS",
                escape_cypher_ident(&c_name)
            ));
        }
        if field.emits_existence_constraint() {
            let c_name = cypher_constraint_name(primary_label, db_name, "not_null");
            statements.push(format!(
                "DROP CONSTRAINT {} IF EXISTS",
                escape_cypher_ident(&c_name)
            ));
        }
        if field.indexed {
            let i_name = field
                .vector_config
                .as_ref()
                .and_then(|vc| vc.index_name.clone())
                .unwrap_or_else(|| {
                    if field.index_type == Some(IndexType::Vector) {
                        canonical_vector_index_name(primary_label, db_name, DdlDialect::Cypher)
                    } else {
                        cypher_index_name(primary_label, db_name)
                    }
                });
            statements.push(format!(
                "DROP INDEX {} IF EXISTS",
                escape_cypher_ident(&i_name)
            ));
        }
        if include_type_constraints {
            let t_name = cypher_constraint_name(primary_label, db_name, "type");
            statements.push(format!(
                "DROP CONSTRAINT {} IF EXISTS",
                escape_cypher_ident(&t_name)
            ));
        }
    }

    for ft in &node.fulltext_indexes {
        let i_name = if ft.name.is_empty() {
            canonical_fulltext_index_name(primary_label, &ft.properties, DdlDialect::Cypher)
        } else {
            ft.name.clone()
        };
        statements.push(format!(
            "DROP INDEX {} IF EXISTS",
            escape_cypher_ident(&i_name)
        ));
    }

    statements
}

/// Emits openCypher DROP statements for a relationship schema.
pub fn emit_cypher_drop_rel_ddl(
    rel: &RelationshipSchema,
    include_type_constraints: bool,
) -> Vec<String> {
    let mut statements = Vec::new();
    let type_name = &rel.type_name;

    for field in rel.fields.values() {
        let db_name = &field.name;
        // Mirror creation order: DROP UNIQUE before DROP NOT NULL. Both use
        // IF EXISTS, so dropping a constraint that was never created is safe.
        if field.unique || field.primary_key {
            let c_name = cypher_rel_constraint_name(type_name, db_name, "unique");
            statements.push(format!(
                "DROP CONSTRAINT {} IF EXISTS",
                escape_cypher_ident(&c_name)
            ));
        }
        if field.emits_existence_constraint() {
            let c_name = cypher_rel_constraint_name(type_name, db_name, "not_null");
            statements.push(format!(
                "DROP CONSTRAINT {} IF EXISTS",
                escape_cypher_ident(&c_name)
            ));
        }
        if field.indexed && !field.primary_key && !field.unique {
            let i_name = field
                .vector_config
                .as_ref()
                .and_then(|vc| vc.index_name.clone())
                .unwrap_or_else(|| {
                    if field.index_type == Some(IndexType::Vector) {
                        canonical_vector_index_name(type_name, db_name, DdlDialect::Cypher)
                    } else {
                        cypher_rel_index_name(type_name, db_name)
                    }
                });
            statements.push(format!(
                "DROP INDEX {} IF EXISTS",
                escape_cypher_ident(&i_name)
            ));
        }
        if include_type_constraints {
            let t_name = cypher_rel_constraint_name(type_name, db_name, "type");
            statements.push(format!(
                "DROP CONSTRAINT {} IF EXISTS",
                escape_cypher_ident(&t_name)
            ));
        }
    }

    for ft in &rel.fulltext_indexes {
        let i_name = if ft.name.is_empty() {
            canonical_fulltext_index_name(type_name, &ft.properties, DdlDialect::Cypher)
        } else {
            ft.name.clone()
        };
        statements.push(format!(
            "DROP INDEX {} IF EXISTS",
            escape_cypher_ident(&i_name)
        ));
    }

    statements
}

// ---------------------------------------------------------------------------
// Memgraph DDL Emitter
// ---------------------------------------------------------------------------

/// Emits Memgraph constraint and index creation statements for a node schema.
pub fn emit_memgraph_node_ddl(node: &NodeSchema) -> Vec<String> {
    let mut statements = emit_node_constraint_ddl(node, "memgraph", false).unwrap_or_default();
    statements.extend(emit_node_index_ddl(node, "memgraph").unwrap_or_default());
    statements
}

/// Emits Memgraph constraint and index drop statements for a node schema.
pub fn emit_memgraph_drop_node_ddl(node: &NodeSchema) -> Vec<String> {
    let mut statements = emit_node_drop_constraint_ddl(node, "memgraph", false).unwrap_or_default();
    statements.extend(emit_node_drop_index_ddl(node, "memgraph").unwrap_or_default());
    statements
}

/// Emits Memgraph constraint and index creation statements for a relationship schema.
pub fn emit_memgraph_rel_ddl(rel: &RelationshipSchema) -> Vec<String> {
    let mut statements = emit_rel_constraint_ddl(rel, "memgraph", false).unwrap_or_default();
    statements.extend(emit_rel_index_ddl(rel, "memgraph").unwrap_or_default());
    statements
}

/// Emits Memgraph constraint and index drop statements for a relationship schema.
pub fn emit_memgraph_drop_rel_ddl(rel: &RelationshipSchema) -> Vec<String> {
    let mut statements = emit_rel_drop_constraint_ddl(rel, "memgraph", false).unwrap_or_default();
    statements.extend(emit_rel_drop_index_ddl(rel, "memgraph").unwrap_or_default());
    statements
}

// ---------------------------------------------------------------------------
// Neo4j Cypher 25 Graph Types Emitter (ALTER CURRENT GRAPH TYPE SET)
// ---------------------------------------------------------------------------

/// Emits Neo4j Cypher 25 `ALTER CURRENT GRAPH TYPE SET { ... }` declarative schema statement.
pub fn emit_cypher25_graph_type_ddl(
    nodes: &[&NodeSchema],
    relationships: &[&RelationshipSchema],
) -> String {
    let mut elements = Vec::new();

    for node in nodes {
        let primary_label = node.primary_label();
        let implied: Vec<&str> = node.labels.iter().skip(1).map(|s| s.as_str()).collect();
        let implied_str = if implied.is_empty() {
            String::new()
        } else {
            format!(":{}", implied.join("&"))
        };

        let mut prop_defs = Vec::new();
        for field in node.fields.values() {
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
            prop_defs.push(format!("{} :: {neo4j_type}{constraint_suffix}", field.name));
        }
        let props_str = if prop_defs.is_empty() {
            String::new()
        } else {
            format!(" {{{}}}", prop_defs.join(", "))
        };

        if implied_str.is_empty() {
            if props_str.is_empty() {
                elements.push(format!("    (:{primary_label})"));
            } else {
                elements.push(format!("    (:{primary_label} =>{props_str})"));
            }
        } else {
            elements.push(format!(
                "    (:{primary_label} => {implied_str}{props_str})"
            ));
        }
    }

    for rel in relationships {
        let type_name = &rel.type_name;
        let mut prop_defs = Vec::new();
        for field in rel.fields.values() {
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
            prop_defs.push(format!("{} :: {neo4j_type}{constraint_suffix}", field.name));
        }
        let props_str = if prop_defs.is_empty() {
            String::new()
        } else {
            format!(" {{{}}}", prop_defs.join(", "))
        };

        let src_label = rel.source_labels.first().map(|s| s.as_str());
        let tgt_label = rel.target_labels.first().map(|s| s.as_str());

        let src_pattern = match src_label {
            Some(s) if !s.is_empty() => format!("(:{s})"),
            _ => "()".to_string(),
        };
        let tgt_pattern = match tgt_label {
            Some(s) if !s.is_empty() => format!("(:{s})"),
            _ => "()".to_string(),
        };

        if props_str.is_empty() {
            elements.push(format!("    {src_pattern}-[:{type_name}]->{tgt_pattern}"));
        } else {
            elements.push(format!(
                "    {src_pattern}-[:{type_name} =>{props_str}]->{tgt_pattern}"
            ));
        }
    }

    let body = elements.join(",\n");
    format!("ALTER CURRENT GRAPH TYPE SET {{\n{body}\n}}")
}

/// Emits Neo4j Cypher 25 `ALTER CURRENT GRAPH TYPE SET {}` to reset the graph type.
pub fn emit_cypher25_drop_graph_type_ddl() -> String {
    "ALTER CURRENT GRAPH TYPE SET {}".to_string()
}

// ---------------------------------------------------------------------------
// ISO GQL DDL Emitter
// ---------------------------------------------------------------------------

/// Emits an ISO GQL `CREATE GRAPH TYPE <name> AS { ... }` DDL definition.
pub fn emit_gql_graph_type_ddl(
    graph_type_name: &str,
    nodes: &[&NodeSchema],
    relationships: &[&RelationshipSchema],
) -> String {
    let mut elements = Vec::new();

    for node in nodes {
        let primary_label = node.primary_label();
        let mut prop_defs = Vec::new();
        for field in node.fields.values() {
            let gql_type = field_type_to_gql(&field.field_type);
            let not_null = if !field.nullable || field.primary_key {
                " NOT NULL"
            } else {
                ""
            };
            prop_defs.push(format!("{} {}{not_null}", field.name, gql_type));
        }
        let props_str = if prop_defs.is_empty() {
            String::new()
        } else {
            format!(" ({})", prop_defs.join(", "))
        };
        let key_str = if let Some(ref pk) = node.primary_key {
            format!(" KEY ({pk})")
        } else {
            String::new()
        };
        elements.push(format!("    NODE {primary_label}{props_str}{key_str}"));
    }

    for rel in relationships {
        let type_name = &rel.type_name;
        let mut prop_defs = Vec::new();
        for field in rel.fields.values() {
            let gql_type = field_type_to_gql(&field.field_type);
            let not_null = if !field.nullable || field.primary_key {
                " NOT NULL"
            } else {
                ""
            };
            prop_defs.push(format!("{} {}{not_null}", field.name, gql_type));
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
                format!(" CONNECTING ({s} TO {t})")
            }
            _ => String::new(),
        };

        elements.push(format!("    EDGE {type_name}{connecting_str}{props_str}"));
    }

    let body = elements.join(",\n");
    format!("CREATE GRAPH TYPE {graph_type_name} AS {{\n{body}\n}}")
}

/// Emits an experimental `ALTER CURRENT GRAPH TYPE ADD NODE TYPE` DDL statement.
pub fn emit_gql_alter_node_ddl(node: &NodeSchema) -> String {
    let primary_label = node.primary_label();
    let mut prop_defs = Vec::new();

    for field in node.fields.values() {
        let gql_type = field_type_to_gql(&field.field_type);
        let optional_marker = if field.primary_key || field.unique || !field.nullable {
            ""
        } else {
            "?"
        };
        prop_defs.push(format!("{} :: {gql_type}{optional_marker}", field.name));
    }

    let props_str = if prop_defs.is_empty() {
        String::new()
    } else {
        format!(" {{{}}}", prop_defs.join(", "))
    };

    format!("ALTER CURRENT GRAPH TYPE ADD NODE TYPE (:{primary_label}{props_str})")
}

/// Emits an experimental `ALTER CURRENT GRAPH TYPE ADD RELATIONSHIP TYPE` DDL statement.
pub fn emit_gql_alter_rel_ddl(
    rel: &RelationshipSchema,
    source_label: Option<&str>,
    target_label: Option<&str>,
) -> String {
    let type_name = &rel.type_name;
    let mut prop_defs = Vec::new();

    for field in rel.fields.values() {
        let gql_type = field_type_to_gql(&field.field_type);
        prop_defs.push(format!("{} :: {gql_type}", field.name));
    }

    let props_str = if prop_defs.is_empty() {
        String::new()
    } else {
        format!(" {{{}}}", prop_defs.join(", "))
    };

    let src_label = source_label.or_else(|| rel.source_labels.first().map(|s| s.as_str()));
    let tgt_label = target_label.or_else(|| rel.target_labels.first().map(|s| s.as_str()));

    let src_pattern = match src_label {
        Some(s) if !s.is_empty() => format!("(:{s})"),
        _ => "()".to_string(),
    };
    let tgt_pattern = match tgt_label {
        Some(s) if !s.is_empty() => format!("(:{s})"),
        _ => "()".to_string(),
    };

    format!(
        "ALTER CURRENT GRAPH TYPE ADD RELATIONSHIP TYPE {src_pattern}-[:{type_name}{props_str}]->{tgt_pattern}"
    )
}

/// Emits an ISO GQL `DROP GRAPH TYPE` DDL statement.
pub fn emit_gql_drop_graph_type_ddl(graph_type_name: &str) -> String {
    format!("DROP GRAPH TYPE {graph_type_name} IF EXISTS")
}

// ---------------------------------------------------------------------------
// SQL:2023 PGQ DDL Emitter (PostgreSQL / DuckPGQ)
// ---------------------------------------------------------------------------

pub(crate) fn escape_sql_ident(ident: &str) -> String {
    format!("\"{}\"", ident.replace('"', "\"\""))
}

fn escape_sql_string_literal(value: &str) -> String {
    value.replace('\'', "''")
}

fn escape_sql_ident_if_needed(ident: &str) -> String {
    let plain = !ident.is_empty()
        && !ident.chars().next().is_some_and(|ch| ch.is_ascii_digit())
        && ident
            .chars()
            .all(|ch| ch == '_' || ch.is_ascii_alphanumeric());
    if plain {
        ident.to_string()
    } else {
        escape_sql_ident(ident)
    }
}

/// Quotes an openCypher identifier only when it is not a plain name.
///
/// Neo4j, Memgraph and FalkorDB accept backtick-quoted labels, property names and
/// index/constraint names, so names with spaces or punctuation stay executable.
pub(crate) fn escape_cypher_ident(ident: &str) -> String {
    let plain = !ident.is_empty()
        && !ident.chars().next().is_some_and(|ch| ch.is_ascii_digit())
        && ident.chars().all(|ch| ch == '_' || ch.is_alphanumeric());
    if plain {
        ident.to_string()
    } else {
        format!("`{}`", ident.replace('`', "``"))
    }
}

/// Emits a guarded PostgreSQL `ADD CONSTRAINT ... UNIQUE` statement.
///
/// PostgreSQL has no `ADD CONSTRAINT IF NOT EXISTS`, so a second schema
/// application would otherwise fail before later indexes run. The `DO` block
/// checks `pg_constraint` first and leaves an existing constraint untouched.
pub(crate) fn pgq_add_unique_constraint_ddl(
    table: &str,
    constraint: &str,
    columns: &[&str],
) -> String {
    let q_table = escape_sql_ident(table);
    let q_constraint = escape_sql_ident_if_needed(constraint);
    let cols = columns
        .iter()
        .map(|column| escape_sql_ident(column))
        .collect::<Vec<_>>()
        .join(", ");
    let table_literal = escape_sql_string_literal(&q_table);
    let constraint_literal = escape_sql_string_literal(constraint);
    format!(
        "DO $voyager$\nBEGIN\n  IF NOT EXISTS (\n    SELECT 1 FROM pg_constraint\n    WHERE conname = '{constraint_literal}'\n      AND conrelid = '{table_literal}'::regclass\n  ) THEN\n    ALTER TABLE {q_table} ADD CONSTRAINT {q_constraint} UNIQUE ({cols});\n  END IF;\nEND\n$voyager$;"
    )
}

/// Parses and validates a dialect string for SQL table DDL generation.
///
/// Dialect aliases are shared with [`DdlDialect::parse_str`], so table DDL
/// accepts the same spellings as query compilation (`duck_pgq`, `postgres_age`,
/// etc.). Only the relational SQL families are valid for table DDL.
pub fn parse_table_ddl_dialect(dialect: &str) -> Result<DdlDialect> {
    match DdlDialect::parse_str(dialect) {
        Some(family @ (DdlDialect::Sql | DdlDialect::DuckDb)) => Ok(family),
        _ => Err(Error::UnsupportedDialect {
            dialect: dialect.to_string(),
            feature: "relational table DDL generation (supported: 'postgres', 'duckdb')"
                .to_string(),
        }),
    }
}

/// Maps a canonical `FieldType` to dialect-specific SQL column data type.
///
/// Supported dialects: PostgreSQL (`DdlDialect::Sql`) and DuckDB (`DdlDialect::DuckDb`).
/// For types that cannot be represented in the chosen dialect, returns
/// `Error::UnsupportedFeature` naming the field.
pub fn field_type_to_sql(ft: &FieldType, dialect: DdlDialect, field_name: &str) -> Result<String> {
    let dialect_name = match dialect {
        DdlDialect::DuckDb => "duckdb",
        _ => "postgres",
    };

    match ft {
        FieldType::String => Ok(match dialect {
            DdlDialect::DuckDb => "VARCHAR".to_string(),
            _ => "TEXT".to_string(),
        }),
        FieldType::Int64 => Ok("BIGINT".to_string()),
        FieldType::Float64 => Ok("DOUBLE PRECISION".to_string()),
        FieldType::Boolean => Ok("BOOLEAN".to_string()),
        FieldType::DateTime => Ok(match dialect {
            DdlDialect::DuckDb => "TIMESTAMPTZ".to_string(),
            _ => "TIMESTAMP WITH TIME ZONE".to_string(),
        }),
        FieldType::Date => Ok("DATE".to_string()),
        FieldType::Time => Ok(match dialect {
            DdlDialect::DuckDb => "TIME".to_string(),
            _ => "TIME WITHOUT TIME ZONE".to_string(),
        }),
        FieldType::Duration => Ok("INTERVAL".to_string()),
        FieldType::Bytes => Ok(match dialect {
            DdlDialect::DuckDb => "BLOB".to_string(),
            _ => "BYTEA".to_string(),
        }),
        FieldType::Point => match dialect {
            DdlDialect::DuckDb => Err(Error::UnsupportedFeature {
                dialect: dialect_name.to_string(),
                feature: format!("column '{field_name}' of type POINT"),
            }),
            _ => Ok("POINT".to_string()),
        },
        FieldType::Map => Ok(match dialect {
            DdlDialect::DuckDb => "JSON".to_string(),
            _ => "JSONB".to_string(),
        }),
        FieldType::Any => Ok(match dialect {
            DdlDialect::DuckDb => "VARCHAR".to_string(),
            _ => "TEXT".to_string(),
        }),
        FieldType::List(inner) => match (dialect, inner.as_ref()) {
            (DdlDialect::DuckDb, FieldType::String | FieldType::Any) => Ok("VARCHAR[]".to_string()),
            (DdlDialect::DuckDb, FieldType::Int64) => Ok("BIGINT[]".to_string()),
            (DdlDialect::DuckDb, FieldType::Float64) => Ok("DOUBLE PRECISION[]".to_string()),
            (DdlDialect::DuckDb, FieldType::Boolean) => Ok("BOOLEAN[]".to_string()),
            (DdlDialect::DuckDb, FieldType::Date) => Ok("DATE[]".to_string()),
            (DdlDialect::DuckDb, FieldType::Time) => Ok("TIME[]".to_string()),
            (DdlDialect::DuckDb, FieldType::DateTime) => Ok("TIMESTAMPTZ[]".to_string()),
            (DdlDialect::DuckDb, FieldType::Duration) => Ok("INTERVAL[]".to_string()),
            (DdlDialect::DuckDb, FieldType::Bytes) => Ok("BLOB[]".to_string()),
            (DdlDialect::DuckDb, FieldType::Point) => Err(Error::UnsupportedFeature {
                dialect: dialect_name.to_string(),
                feature: format!("column '{field_name}' of type LIST<POINT>"),
            }),
            (DdlDialect::DuckDb, FieldType::Map | FieldType::List(_)) => Ok("JSON".to_string()),
            (DdlDialect::DuckDb, FieldType::Custom(custom)) => {
                let inner_sql =
                    field_type_to_sql(&FieldType::parse_str(custom), dialect, field_name)?;
                Ok(format!("{inner_sql}[]"))
            }
            (_, inner_ft) => match postgres_list_type(inner_ft) {
                Some(pg_type) => Ok(pg_type.to_string()),
                None => match inner_ft {
                    FieldType::Custom(custom) => {
                        let inner_sql =
                            field_type_to_sql(&FieldType::parse_str(custom), dialect, field_name)?;
                        Ok(format!("{inner_sql}[]"))
                    }
                    _ => Err(Error::UnsupportedFeature {
                        dialect: dialect_name.to_string(),
                        feature: format!("column '{field_name}' of list type"),
                    }),
                },
            },
        },
        FieldType::Custom(s) => {
            let upper = s.trim().to_ascii_uppercase();
            match upper.as_str() {
                "STR" | "STRING" | "TEXT" | "VARCHAR" => Ok(match dialect {
                    DdlDialect::DuckDb => "VARCHAR".to_string(),
                    _ => "TEXT".to_string(),
                }),
                "INT" | "INT64" | "INTEGER" | "BIGINT" | "INT8" => Ok("BIGINT".to_string()),
                "SMALLINT" | "INT2" | "INT4" => Ok("INTEGER".to_string()),
                "FLOAT" | "FLOAT64" | "DOUBLE" | "REAL" | "FLOAT8" => {
                    Ok("DOUBLE PRECISION".to_string())
                }
                "FLOAT4" => Ok("REAL".to_string()),
                "BOOL" | "BOOLEAN" => Ok("BOOLEAN".to_string()),
                "DATETIME" | "TIMESTAMP" | "TIMESTAMPTZ" => Ok(match dialect {
                    DdlDialect::DuckDb => "TIMESTAMPTZ".to_string(),
                    _ => "TIMESTAMP WITH TIME ZONE".to_string(),
                }),
                "DATE" => Ok("DATE".to_string()),
                "TIME" | "TIMETZ" => Ok(match dialect {
                    DdlDialect::DuckDb => "TIME".to_string(),
                    _ => "TIME WITHOUT TIME ZONE".to_string(),
                }),
                "DURATION" | "INTERVAL" => Ok("INTERVAL".to_string()),
                "DECIMAL" | "NUMERIC" => Ok("NUMERIC".to_string()),
                "BYTES" | "BYTEA" | "BLOB" => Ok(match dialect {
                    DdlDialect::DuckDb => "BLOB".to_string(),
                    _ => "BYTEA".to_string(),
                }),
                "JSON" | "JSONB" | "MAP" | "DICT" => Ok(match dialect {
                    DdlDialect::DuckDb => "JSON".to_string(),
                    _ => "JSONB".to_string(),
                }),
                "LIST" | "ARRAY" => Ok(match dialect {
                    DdlDialect::DuckDb => "VARCHAR[]".to_string(),
                    _ => "TEXT[]".to_string(),
                }),
                "POINT" => match dialect {
                    DdlDialect::DuckDb => Err(Error::UnsupportedFeature {
                        dialect: dialect_name.to_string(),
                        feature: format!("column '{field_name}' of type POINT"),
                    }),
                    _ => Ok("POINT".to_string()),
                },
                "VECTOR" => match dialect {
                    DdlDialect::DuckDb => Ok("FLOAT[]".to_string()),
                    _ => Err(Error::UnsupportedFeature {
                        dialect: dialect_name.to_string(),
                        feature: format!(
                            "column '{field_name}' of type VECTOR (requires pgvector extension)"
                        ),
                    }),
                },
                _ => Err(Error::UnsupportedFeature {
                    dialect: dialect_name.to_string(),
                    feature: format!("column '{field_name}' with unsupported type '{s}'"),
                }),
            }
        }
    }
}

/// Maps a descriptor to a SQL column type, including vector storage types.
///
/// DuckDB vss HNSW indexes require `FLOAT[N]`, and pgvector requires `vector(N)`.
/// A vector property without a known dimension is rejected with a clear error
/// instead of emitting a column that cannot back its index.
pub fn field_type_to_sql_field(
    field: &FieldDescriptor,
    dialect: DdlDialect,
    field_name: &str,
) -> Result<String> {
    let Some(config) = field.vector_config.as_ref() else {
        return field_type_to_sql(&field.field_type, dialect, field_name);
    };
    if config.dimensions == 0 {
        return Err(Error::UnsupportedFeature {
            dialect: match dialect {
                DdlDialect::DuckDb => "duckdb".to_string(),
                _ => "postgres".to_string(),
            },
            feature: format!(
                "vector column '{field_name}' without a known dimension; declare it with a positive number of dimensions"
            ),
        });
    }
    match dialect {
        DdlDialect::DuckDb => Ok(format!("FLOAT[{}]", config.dimensions)),
        DdlDialect::Sql => Ok(format!("vector({})", config.dimensions)),
        _ => Err(Error::UnsupportedFeature {
            dialect: format!("{dialect:?}"),
            feature: format!("vector column '{field_name}' on a non-relational dialect"),
        }),
    }
}

/// Returns the SQL:2023 PGQ vertex table name for a node label.
///
/// The table name is the primary label folded to ASCII lower case. That is the
/// same rule the SQL constraint and index emitters use, so the property graph
/// statement, `ALTER TABLE` constraints and `CREATE INDEX` statements target the
/// same table.
pub fn pgq_vertex_table_name(label: &str) -> String {
    label.to_ascii_lowercase()
}

/// Returns the SQL:2023 PGQ edge table name for a relationship type.
///
/// Like [`pgq_vertex_table_name`], the name is the type folded to ASCII lower
/// case, matching the SQL constraint and index emitters.
pub fn pgq_edge_table_name(type_name: &str) -> String {
    type_name.to_ascii_lowercase()
}

/// Returns the source endpoint foreign-key column name for an edge table.
///
/// The role (`src`) plus the endpoint node's primary-key column (`pid`) keeps
/// the source and destination columns distinct even for a self-relationship.
pub(crate) fn pgq_edge_source_key(primary_key: &str) -> String {
    format!("src_{primary_key}")
}

/// Returns the destination endpoint foreign-key column name for an edge table.
///
/// See [`pgq_edge_source_key`] for the naming rule.
pub(crate) fn pgq_edge_destination_key(primary_key: &str) -> String {
    format!("dst_{primary_key}")
}

/// Returns the sequence name for a DuckDB edge table surrogate key.
pub fn pgq_edge_sequence_name(type_name: &str, surrogate_col: &str) -> String {
    format!("seq_{}_{}", pgq_edge_table_name(type_name), surrogate_col)
}

/// Resolves a non-clashing surrogate key column name for an edge table.
///
/// Defaults to `"id"`. If a field named `"id"` exists in the relationship model,
/// tries `"<edge_table>_id"`, then `"edge_id"`, and finally `"id_{counter}"`,
/// ensuring no collision with declared fields or endpoint foreign-key columns.
pub fn resolve_edge_surrogate_key_name(
    rel: &RelationshipSchema,
    src_key: &str,
    dst_key: &str,
) -> String {
    let edge_table = pgq_edge_table_name(&rel.type_name);
    let is_available =
        |name: &str| !rel.fields.contains_key(name) && name != src_key && name != dst_key;

    if is_available("id") {
        return "id".to_string();
    }
    let candidate_table_id = format!("{edge_table}_id");
    if is_available(&candidate_table_id) {
        return candidate_table_id;
    }
    if is_available("edge_id") {
        return "edge_id".to_string();
    }
    let mut counter = 1;
    loop {
        let candidate_n = format!("id_{counter}");
        if is_available(&candidate_n) {
            return candidate_n;
        }
        counter += 1;
    }
}

/// Emits a `CREATE TABLE IF NOT EXISTS` statement for a single node schema.
pub fn emit_node_table_ddl(node: &NodeSchema, dialect: &str) -> Result<String> {
    let ddl_dialect = parse_table_ddl_dialect(dialect)?;
    let table = pgq_vertex_table_name(node.primary_label());
    let q_table = escape_sql_ident(&table);

    let mut columns = Vec::new();

    for field in node.fields.values() {
        let q_col = escape_sql_ident(&field.name);
        let sql_type = field_type_to_sql_field(field, ddl_dialect, &field.name)?;
        let nullability = if field.primary_key || !field.nullable {
            " NOT NULL"
        } else {
            ""
        };
        columns.push(format!("{q_col} {sql_type}{nullability}"));
    }

    if let Some(ref pk) = node.primary_key {
        columns.push(format!("PRIMARY KEY ({})", escape_sql_ident(pk)));
    }

    Ok(format!(
        "CREATE TABLE IF NOT EXISTS {q_table} (\n  {}\n);",
        columns.join(",\n  ")
    ))
}

/// Emits a `CREATE TABLE IF NOT EXISTS` statement for a single relationship schema.
pub fn emit_rel_table_ddl(
    rel: &RelationshipSchema,
    nodes: &[&NodeSchema],
    dialect: &str,
) -> Result<String> {
    let ddl_dialect = parse_table_ddl_dialect(dialect)?;
    let table = pgq_edge_table_name(&rel.type_name);
    let q_table = escape_sql_ident(&table);

    if rel.source_labels.len() > 1 || rel.target_labels.len() > 1 {
        return Err(Error::UnsupportedFeature {
            dialect: "SQL/PGQ".to_string(),
            feature: format!(
                "relationship '{}' with multiple source or target labels; SQL/PGQ edge tables need one explicit endpoint pair per edge table",
                rel.name
            ),
        });
    }

    let src_label = rel
        .source_labels
        .first()
        .map(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Error::SchemaError(format!(
                "Relationship '{}' is missing source_labels. SQL table DDL requires explicit vertex source endpoints.",
                rel.name
            ))
        })?;
    let tgt_label = rel
        .target_labels
        .first()
        .map(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Error::SchemaError(format!(
                "Relationship '{}' is missing target_labels. SQL table DDL requires explicit vertex target endpoints.",
                rel.name
            ))
        })?;

    let src_table = pgq_vertex_table_name(src_label);
    let tgt_table = pgq_vertex_table_name(tgt_label);

    let src_node = nodes
        .iter()
        .find(|n| n.labels.iter().any(|l| l == src_label) || n.name == src_label);
    let tgt_node = nodes
        .iter()
        .find(|n| n.labels.iter().any(|l| l == tgt_label) || n.name == tgt_label);

    let src_ref_col = src_node
        .and_then(|n| n.primary_key.as_deref())
        .unwrap_or("id");
    let tgt_ref_col = tgt_node
        .and_then(|n| n.primary_key.as_deref())
        .unwrap_or("id");

    let src_col_type = if let Some(n) = src_node {
        if let Some(f) = n.fields.get(src_ref_col) {
            field_type_to_sql(&f.field_type, ddl_dialect, &f.name)?
        } else {
            "BIGINT".to_string()
        }
    } else {
        "BIGINT".to_string()
    };

    let tgt_col_type = if let Some(n) = tgt_node {
        if let Some(f) = n.fields.get(tgt_ref_col) {
            field_type_to_sql(&f.field_type, ddl_dialect, &f.name)?
        } else {
            "BIGINT".to_string()
        }
    } else {
        "BIGINT".to_string()
    };

    let src_key = pgq_edge_source_key(src_ref_col);
    let tgt_key = pgq_edge_destination_key(tgt_ref_col);

    let q_src_key = escape_sql_ident(&src_key);
    let q_tgt_key = escape_sql_ident(&tgt_key);
    let q_src_table = escape_sql_ident(&src_table);
    let q_tgt_table = escape_sql_ident(&tgt_table);
    let q_src_ref_col = escape_sql_ident(src_ref_col);
    let q_tgt_ref_col = escape_sql_ident(tgt_ref_col);

    let mut columns = Vec::new();

    let explicit_pk = rel.derived_primary_key()?;
    if explicit_pk.is_none() {
        let surrogate_name = resolve_edge_surrogate_key_name(rel, &src_key, &tgt_key);
        let q_surrogate = escape_sql_ident(&surrogate_name);
        let surrogate_col_def = match ddl_dialect {
            DdlDialect::DuckDb => {
                let seq_name = pgq_edge_sequence_name(&rel.type_name, &surrogate_name);
                format!("{q_surrogate} BIGINT DEFAULT nextval('{seq_name}') PRIMARY KEY")
            }
            _ => {
                format!("{q_surrogate} BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY")
            }
        };
        columns.push(surrogate_col_def);
    }

    columns.push(format!(
        "{q_src_key} {src_col_type} NOT NULL REFERENCES {q_src_table} ({q_src_ref_col})"
    ));
    columns.push(format!(
        "{q_tgt_key} {tgt_col_type} NOT NULL REFERENCES {q_tgt_table} ({q_tgt_ref_col})"
    ));

    for field in rel.fields.values() {
        let q_col = escape_sql_ident(&field.name);
        let sql_type = field_type_to_sql_field(field, ddl_dialect, &field.name)?;
        let nullability = if field.primary_key || !field.nullable {
            " NOT NULL"
        } else {
            ""
        };
        columns.push(format!("{q_col} {sql_type}{nullability}"));
    }

    if let Some(ref pk_name) = explicit_pk {
        columns.push(format!("PRIMARY KEY ({})", escape_sql_ident(pk_name)));
    }

    Ok(format!(
        "CREATE TABLE IF NOT EXISTS {q_table} (\n  {}\n);",
        columns.join(",\n  ")
    ))
}

/// Emits `CREATE TABLE IF NOT EXISTS` statements for a set of nodes and relationships.
///
/// Node tables are emitted before edge tables so that foreign-key references succeed.
/// For DuckDB, sequences for edge table surrogate keys are emitted before the edge tables.
pub fn emit_table_ddl(
    nodes: &[&NodeSchema],
    relationships: &[&RelationshipSchema],
    dialect: &str,
) -> Result<Vec<String>> {
    let ddl_dialect = parse_table_ddl_dialect(dialect)?;
    let mut statements = Vec::new();
    for node in nodes {
        statements.push(emit_node_table_ddl(node, dialect)?);
    }
    for rel in relationships {
        if matches!(ddl_dialect, DdlDialect::DuckDb) {
            let explicit_pk = rel.derived_primary_key()?;
            if explicit_pk.is_none() {
                let src_label = rel.source_labels.first().map(|s| s.as_str()).unwrap_or("");
                let tgt_label = rel.target_labels.first().map(|s| s.as_str()).unwrap_or("");
                let src_node = nodes
                    .iter()
                    .find(|n| n.labels.iter().any(|l| l == src_label) || n.name == src_label);
                let tgt_node = nodes
                    .iter()
                    .find(|n| n.labels.iter().any(|l| l == tgt_label) || n.name == tgt_label);
                let src_ref_col = src_node
                    .and_then(|n| n.primary_key.as_deref())
                    .unwrap_or("id");
                let tgt_ref_col = tgt_node
                    .and_then(|n| n.primary_key.as_deref())
                    .unwrap_or("id");
                let src_key = pgq_edge_source_key(src_ref_col);
                let tgt_key = pgq_edge_destination_key(tgt_ref_col);
                let surrogate_name = resolve_edge_surrogate_key_name(rel, &src_key, &tgt_key);
                let seq_name = pgq_edge_sequence_name(&rel.type_name, &surrogate_name);
                statements.push(format!("CREATE SEQUENCE IF NOT EXISTS {seq_name};"));
            }
        }
        statements.push(emit_rel_table_ddl(rel, nodes, dialect)?);
    }
    Ok(statements)
}

/// Emits a SQL:2023 PGQ / DuckPGQ `CREATE PROPERTY GRAPH` DDL statement.
///
/// # Endpoints and Key Convention Note
/// SQL:2023 PGQ edge tables require explicit vertex endpoints (`source_labels` and `target_labels`).
/// If any relationship has empty endpoints, this function returns an `Err`.
///
/// Vertex tables are named after the node's primary label in lower case and
/// edge tables after the relationship type in lower case (see
/// [`pgq_vertex_table_name`] and [`pgq_edge_table_name`]). Edge source and
/// destination columns are `src_<node key>` and `dst_<node key>` (see
/// [`pgq_edge_source_key`] and [`pgq_edge_destination_key`]), so a
/// self-relationship gets two distinct columns. All table, label, key and
/// property identifiers are double-quoted to preserve their case on PostgreSQL.
///
/// When an endpoint node is not present in `nodes`, the emitter cannot know its
/// key column and falls back to the `id` key so the statement remains
/// well-formed. Callers that only have a relationship should resolve its
/// endpoint nodes from their registry first.
pub fn emit_pgq_property_graph_ddl(
    graph_name: &str,
    nodes: &[&NodeSchema],
    relationships: &[&RelationshipSchema],
) -> Result<String> {
    emit_pgq_property_graph_ddl_with_dialect(graph_name, nodes, relationships, "postgres")
}

/// Refuses DuckPGQ property-graph DDL graph names containing a quote character.
///
/// DuckPGQ does not persist a property graph whose name contains a single quote,
/// double quote or backtick, so DuckPGQ DDL rejects those names before any I/O.
/// The check is limited to DuckPGQ; PostgreSQL SQL/PGQ behaviour is unchanged.
pub fn validate_duckpgq_graph_name(graph_name: &str) -> Result<()> {
    if graph_name.contains('\'') || graph_name.contains('"') || graph_name.contains('`') {
        return Err(Error::InvalidInput(format!(
            "DuckPGQ property-graph DDL refuses graph name {graph_name:?}: graph names containing a quote character (' or \" or `) are not allowed because DuckPGQ does not persist a property graph whose name contains a quote; use a plain identifier such as my_graph"
        )));
    }
    Ok(())
}

/// Emits a SQL:2023 PGQ / DuckPGQ `CREATE PROPERTY GRAPH` DDL statement with explicit dialect targeting.
pub fn emit_pgq_property_graph_ddl_with_dialect(
    graph_name: &str,
    nodes: &[&NodeSchema],
    relationships: &[&RelationshipSchema],
    dialect: &str,
) -> Result<String> {
    let ddl_dialect = parse_table_ddl_dialect(dialect)?;
    let is_duckdb = matches!(ddl_dialect, DdlDialect::DuckDb);
    if is_duckdb {
        validate_duckpgq_graph_name(graph_name)?;
    }

    for node in nodes {
        if node.primary_key.is_none() {
            return Err(Error::SchemaError(format!(
                "SQL/PGQ requires a primary key on node '{}'; declare a field with primary_key=True",
                node.primary_label()
            )));
        }
    }

    let v_clauses: Vec<String> = nodes
        .iter()
        .map(|node| pgq_vertex_table_clause(node, is_duckdb))
        .collect();
    let e_clauses: Vec<String> = relationships
        .iter()
        .map(|rel| pgq_edge_table_clause(rel, nodes, is_duckdb))
        .collect::<Result<Vec<_>>>()?;

    Ok(emit_pgq_property_graph_ddl_from_clauses(
        graph_name, &v_clauses, &e_clauses,
    ))
}

/// Emits a `CREATE PROPERTY GRAPH` statement from already-rendered element clauses.
pub(crate) fn emit_pgq_property_graph_ddl_from_clauses(
    graph_name: &str,
    vertex_clauses: &[String],
    edge_clauses: &[String],
) -> String {
    let vertices_block = vertex_clauses.join(",\n");
    let edges_block = edge_clauses.join(",\n");

    let mut ddl = format!("CREATE PROPERTY GRAPH {graph_name}\n");
    if !vertices_block.is_empty() {
        ddl.push_str(&format!("  VERTEX TABLES (\n{vertices_block}\n  )\n"));
    }
    if !edges_block.is_empty() {
        ddl.push_str(&format!("  EDGE TABLES (\n{edges_block}\n  )"));
    }
    ddl.push(';');
    ddl
}

pub(crate) fn pgq_vertex_table_clause(node: &NodeSchema, is_duckdb: bool) -> String {
    let primary_label = node.primary_label();
    let table_name = pgq_vertex_table_name(primary_label);
    let q_table = escape_sql_ident(&table_name);
    let labels_clause = {
        let labels: Vec<&str> = if node.labels.is_empty() {
            vec![primary_label]
        } else {
            node.labels.iter().map(String::as_str).collect()
        };
        labels
            .iter()
            .map(|label| format!("LABEL {}", escape_sql_ident(label)))
            .collect::<Vec<_>>()
            .join(" ")
    };

    if is_duckdb {
        // DuckPGQ automatically exposes all columns and rejects KEY and PROPERTIES clauses.
        return format!("    {q_table} {labels_clause}");
    }

    let props_clause = if node.fields.is_empty() {
        String::new()
    } else {
        let field_names: Vec<String> = node.fields.keys().map(|k| escape_sql_ident(k)).collect();
        format!(" PROPERTIES ({})", field_names.join(", "))
    };

    if let Some(ref pk) = node.primary_key {
        format!(
            "    {q_table} KEY ({}) {labels_clause}{props_clause}",
            escape_sql_ident(pk)
        )
    } else {
        format!("    {q_table} {labels_clause}{props_clause}")
    }
}

pub(crate) fn pgq_edge_table_clause(
    rel: &RelationshipSchema,
    nodes: &[&NodeSchema],
    is_duckdb: bool,
) -> Result<String> {
    let table_name = pgq_edge_table_name(&rel.type_name);
    let q_table = escape_sql_ident(&table_name);
    let q_label = escape_sql_ident(&rel.type_name);

    if rel.source_labels.len() > 1 || rel.target_labels.len() > 1 {
        return Err(Error::UnsupportedFeature {
            dialect: "SQL/PGQ".to_string(),
            feature: format!(
                "relationship '{}' with multiple source or target labels; SQL/PGQ edge tables need one explicit endpoint pair per edge table",
                rel.name
            ),
        });
    }

    let src_label = rel
        .source_labels
        .first()
        .map(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Error::SchemaError(format!(
                "Relationship '{}' is missing source_labels. SQL:2023 PGQ EDGE TABLES require explicit vertex source endpoints.",
                rel.name
            ))
        })?;
    let tgt_label = rel
        .target_labels
        .first()
        .map(|s| s.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            Error::SchemaError(format!(
                "Relationship '{}' is missing target_labels. SQL:2023 PGQ EDGE TABLES require explicit vertex target endpoints.",
                rel.name
            ))
        })?;

    let src_table = pgq_vertex_table_name(src_label);
    let tgt_table = pgq_vertex_table_name(tgt_label);

    let src_node_pk = nodes
        .iter()
        .find(|n| n.labels.iter().any(|l| l == src_label) || n.name == src_label)
        .and_then(|n| n.primary_key.as_deref());
    let tgt_node_pk = nodes
        .iter()
        .find(|n| n.labels.iter().any(|l| l == tgt_label) || n.name == tgt_label)
        .and_then(|n| n.primary_key.as_deref());

    let src_ref_col = src_node_pk.unwrap_or("id");
    let tgt_ref_col = tgt_node_pk.unwrap_or("id");
    let src_key = pgq_edge_source_key(src_ref_col);
    let tgt_key = pgq_edge_destination_key(tgt_ref_col);

    if is_duckdb {
        // DuckPGQ rejects PROPERTIES clauses on EDGE TABLES.
        Ok(format!(
            "    {q_table}\n      SOURCE KEY ({}) REFERENCES {} ({})\n      DESTINATION KEY ({}) REFERENCES {} ({})\n      LABEL {q_label}",
            escape_sql_ident(&src_key),
            escape_sql_ident(&src_table),
            escape_sql_ident(src_ref_col),
            escape_sql_ident(&tgt_key),
            escape_sql_ident(&tgt_table),
            escape_sql_ident(tgt_ref_col)
        ))
    } else {
        let props_clause = if rel.fields.is_empty() {
            String::new()
        } else {
            let field_names: Vec<String> = rel.fields.keys().map(|k| escape_sql_ident(k)).collect();
            format!(" PROPERTIES ({})", field_names.join(", "))
        };

        Ok(format!(
            "    {q_table}\n      SOURCE KEY ({}) REFERENCES {} ({})\n      DESTINATION KEY ({}) REFERENCES {} ({})\n      LABEL {q_label}{props_clause}",
            escape_sql_ident(&src_key),
            escape_sql_ident(&src_table),
            escape_sql_ident(src_ref_col),
            escape_sql_ident(&tgt_key),
            escape_sql_ident(&tgt_table),
            escape_sql_ident(tgt_ref_col)
        ))
    }
}

/// Emits `ALTER PROPERTY GRAPH ... ADD VERTEX TABLES` for nodes added to an existing graph.
pub fn emit_pgq_alter_add_vertex_tables_ddl(
    graph_name: &str,
    nodes: &[&NodeSchema],
    dialect: &str,
) -> Result<String> {
    if nodes.is_empty() {
        return Ok(String::new());
    }
    let ddl_dialect = parse_table_ddl_dialect(dialect)?;
    let is_duckdb = matches!(ddl_dialect, DdlDialect::DuckDb);
    let clauses: Vec<String> = nodes
        .iter()
        .map(|node| pgq_vertex_table_clause(node, is_duckdb))
        .collect();
    Ok(emit_pgq_alter_add_vertex_clauses_ddl(graph_name, &clauses))
}

/// Emits `ALTER PROPERTY GRAPH ... ADD VERTEX TABLES` from rendered element clauses.
pub(crate) fn emit_pgq_alter_add_vertex_clauses_ddl(
    graph_name: &str,
    clauses: &[String],
) -> String {
    if clauses.is_empty() {
        return String::new();
    }
    format!(
        "ALTER PROPERTY GRAPH {graph_name}\n  ADD VERTEX TABLES (\n{}\n  );",
        clauses.join(",\n")
    )
}

/// Emits `ALTER PROPERTY GRAPH ... ADD EDGE TABLES` for relationships added to an existing graph.
pub fn emit_pgq_alter_add_edge_tables_ddl(
    graph_name: &str,
    nodes: &[&NodeSchema],
    relationships: &[&RelationshipSchema],
    dialect: &str,
) -> Result<String> {
    if relationships.is_empty() {
        return Ok(String::new());
    }
    let ddl_dialect = parse_table_ddl_dialect(dialect)?;
    let is_duckdb = matches!(ddl_dialect, DdlDialect::DuckDb);
    let clauses: Vec<String> = relationships
        .iter()
        .map(|rel| pgq_edge_table_clause(rel, nodes, is_duckdb))
        .collect::<Result<Vec<_>>>()?;
    Ok(emit_pgq_alter_add_edge_clauses_ddl(graph_name, &clauses))
}

/// Emits `ALTER PROPERTY GRAPH ... ADD EDGE TABLES` from rendered element clauses.
pub(crate) fn emit_pgq_alter_add_edge_clauses_ddl(graph_name: &str, clauses: &[String]) -> String {
    if clauses.is_empty() {
        return String::new();
    }
    format!(
        "ALTER PROPERTY GRAPH {graph_name}\n  ADD EDGE TABLES (\n{}\n  );",
        clauses.join(",\n")
    )
}

/// Emits `ALTER PROPERTY GRAPH ... DROP VERTEX TABLES` for vertex tables removed from a graph.
pub fn emit_pgq_alter_drop_vertex_tables_ddl(graph_name: &str, tables: &[String]) -> String {
    if tables.is_empty() {
        return String::new();
    }
    let names: Vec<String> = tables.iter().map(|t| escape_sql_ident(t)).collect();
    format!(
        "ALTER PROPERTY GRAPH {graph_name}\n  DROP VERTEX TABLES ({});",
        names.join(", ")
    )
}

/// Emits `ALTER PROPERTY GRAPH ... DROP EDGE TABLES` for edge tables removed from a graph.
pub fn emit_pgq_alter_drop_edge_tables_ddl(graph_name: &str, tables: &[String]) -> String {
    if tables.is_empty() {
        return String::new();
    }
    let names: Vec<String> = tables.iter().map(|t| escape_sql_ident(t)).collect();
    format!(
        "ALTER PROPERTY GRAPH {graph_name}\n  DROP EDGE TABLES ({});",
        names.join(", ")
    )
}

/// Emits full SQL/PGQ schema DDL in the order they must be executed:
/// 1. Vertex and edge tables (`CREATE TABLE IF NOT EXISTS`)
/// 2. Unique constraints (`ALTER TABLE ADD CONSTRAINT` or `CREATE UNIQUE INDEX`)
/// 3. Secondary indexes (`CREATE INDEX IF NOT EXISTS`)
/// 4. Property graph definition (`CREATE PROPERTY GRAPH`)
pub fn emit_pgq_schema_ddl(
    graph_name: &str,
    nodes: &[&NodeSchema],
    relationships: &[&RelationshipSchema],
    dialect: &str,
) -> Result<Vec<String>> {
    let mut statements = emit_table_ddl(nodes, relationships, dialect)?;

    for node in nodes {
        let mut node_constraints = emit_node_constraint_ddl(node, dialect, false)?;
        statements.append(&mut node_constraints);
    }
    for rel in relationships {
        let mut rel_constraints = emit_rel_constraint_ddl(rel, dialect, false)?;
        statements.append(&mut rel_constraints);
    }

    for node in nodes {
        let mut node_indexes = emit_node_index_ddl(node, dialect)?;
        statements.append(&mut node_indexes);
    }
    for rel in relationships {
        let mut rel_indexes = emit_rel_index_ddl(rel, dialect)?;
        statements.append(&mut rel_indexes);
    }

    let pg_ddl =
        emit_pgq_property_graph_ddl_with_dialect(graph_name, nodes, relationships, dialect)?;
    statements.push(pg_ddl);

    Ok(statements)
}

/// Emits a SQL:2023 PGQ / DuckPGQ `DROP PROPERTY GRAPH` DDL statement.
pub fn emit_pgq_drop_property_graph_ddl(graph_name: &str) -> String {
    format!("DROP PROPERTY GRAPH IF EXISTS {graph_name};")
}

/// Emits a SQL:2023 PGQ / DuckPGQ `DROP PROPERTY GRAPH` DDL statement with explicit dialect targeting.
pub fn emit_pgq_drop_property_graph_ddl_with_dialect(
    graph_name: &str,
    dialect: &str,
) -> Result<String> {
    let ddl_dialect = parse_table_ddl_dialect(dialect)?;
    if matches!(ddl_dialect, DdlDialect::DuckDb) {
        validate_duckpgq_graph_name(graph_name)?;
    }
    Ok(emit_pgq_drop_property_graph_ddl(graph_name))
}

// ---------------------------------------------------------------------------
// Multi-Dialect Pure Index & Constraint DDL Emitters
// ---------------------------------------------------------------------------

/// DDL operation kind for capability checking.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DdlOp {
    /// CREATE INDEX statement generation.
    CreateIndex,
    /// CREATE CONSTRAINT statement generation.
    CreateConstraint,
    /// DROP INDEX statement generation.
    DropIndex,
    /// DROP CONSTRAINT statement generation.
    DropConstraint,
}

impl DdlOp {
    /// Returns canonical DDL query name.
    pub fn name(&self) -> &'static str {
        match self {
            Self::CreateIndex => "CREATE INDEX",
            Self::CreateConstraint => "CREATE CONSTRAINT",
            Self::DropIndex => "DROP INDEX",
            Self::DropConstraint => "DROP CONSTRAINT",
        }
    }
}

pub use crate::schema::DdlDialect;

/// Default graph key name for FalkorDB constraint DDL when no explicit graph name is supplied.
pub const DEFAULT_FALKORDB_GRAPH: &str = "voyager_graph";

fn resolve_falkordb_graph_name(graph_name: Option<&str>) -> Result<&str> {
    let target = graph_name.unwrap_or(DEFAULT_FALKORDB_GRAPH);
    if target.is_empty() || target.chars().any(char::is_whitespace) {
        return Err(Error::EmissionError(format!(
            "Invalid FalkorDB graph name '{target}': must be non-empty and contain no whitespace"
        )));
    }
    Ok(target)
}

fn validate_falkordb_token(kind: &str, token: &str) -> Result<()> {
    if token.is_empty() || token.chars().any(char::is_whitespace) {
        return Err(Error::EmissionError(format!(
            "Invalid FalkorDB {kind} '{token}': must be non-empty and contain no whitespace"
        )));
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum FalkorEntityKind {
    Node,
    Relationship,
}

impl FalkorEntityKind {
    fn command_keyword(self) -> &'static str {
        match self {
            Self::Node => "NODE",
            Self::Relationship => "RELATIONSHIP",
        }
    }

    fn index_pattern(self, label_or_type: &str, prop: &str) -> String {
        match self {
            Self::Node => format!("FOR (n:{label_or_type}) ON (n.{prop})"),
            Self::Relationship => format!("FOR ()-[r:{label_or_type}]-() ON (r.{prop})"),
        }
    }
}

fn emit_falkordb_constraint_commands<'a>(
    fields: impl Iterator<Item = &'a FieldDescriptor>,
    entity_kind: FalkorEntityKind,
    label_or_type: &str,
    graph_name: Option<&str>,
    is_drop: bool,
) -> Result<Vec<String>> {
    let target_graph = resolve_falkordb_graph_name(graph_name)?;
    validate_falkordb_token("label/type", label_or_type)?;
    let entity_kw = entity_kind.command_keyword();
    let mut statements = Vec::new();
    for field in fields {
        let db_name = &field.name;
        let is_unique = field.unique || field.primary_key;
        let is_mandatory = field.emits_existence_constraint();
        if !is_unique && !is_mandatory {
            continue;
        }
        validate_falkordb_token("property name", db_name)?;
        if is_unique {
            let pattern = entity_kind.index_pattern(label_or_type, db_name);
            if is_drop {
                statements.push(format!(
                    "GRAPH.CONSTRAINT DROP {target_graph} UNIQUE {entity_kw} {label_or_type} PROPERTIES 1 {db_name}"
                ));
                statements.push(format!("DROP INDEX {pattern}"));
            } else {
                statements.push(format!("CREATE INDEX {pattern}"));
                statements.push(format!(
                    "GRAPH.CONSTRAINT CREATE {target_graph} UNIQUE {entity_kw} {label_or_type} PROPERTIES 1 {db_name}"
                ));
            }
        }
        if is_mandatory {
            let verb = if is_drop { "DROP" } else { "CREATE" };
            statements.push(format!(
                "GRAPH.CONSTRAINT {verb} {target_graph} MANDATORY {entity_kw} {label_or_type} PROPERTIES 1 {db_name}"
            ));
        }
    }
    Ok(statements)
}

/// Checks dialect compatibility for a given DDL operation, returning the dialect family.
///
/// The alias table lives in [`DdlDialect::parse_str`] and is shared with query
/// compilation and table DDL, so every spelling the query side accepts reaches
/// the same DDL family here. Unknown dialects are rejected instead of silently
/// falling back to openCypher DDL.
pub(crate) fn ensure_ddl_supported(dialect: &str, op: DdlOp) -> Result<DdlDialect> {
    let Some(family) = DdlDialect::parse_str(dialect) else {
        return Err(Error::UnsupportedDialect {
            dialect: format!("'{dialect}'"),
            feature: "DDL generation. Supported DDL dialects: cypher/opencypher/neo4j, memgraph, sql/postgres/postgresql/sql_pgq/pgq, falkordb/falkor, age/apache_age/postgres_age, and duckdb/duckpgq/duck_pgq".to_string(),
        });
    };
    match family {
        DdlDialect::Age if matches!(op, DdlOp::CreateConstraint | DdlOp::DropConstraint) => {
            Err(Error::UnsupportedDialect {
                dialect: "Apache AGE".to_string(),
                feature: format!(
                    "Cypher '{}' queries. Indexes and constraints in Apache AGE must be defined directly on the underlying PostgreSQL relational tables (e.g. CREATE INDEX ON \"<graph>\".\"<Label>\" USING gin (properties)).",
                    op.name()
                ),
            })
        }
        other => Ok(other),
    }
}

/// Predicate identifying whether a field requires a pure index (excluding unique/primary_key).
#[inline]
pub(crate) fn is_pure_index_field(field: &FieldDescriptor) -> bool {
    field.indexed && !field.unique && !field.primary_key
}

/// Emits CREATE INDEX DDL statements for a single node across dialects, using default graph targeting.
pub fn emit_node_index_ddl(node: &NodeSchema, dialect: &str) -> Result<Vec<String>> {
    emit_node_index_ddl_with_graph(node, dialect, None)
}

/// Emits CREATE INDEX DDL statements for a single node across dialects with an optional graph name.
pub fn emit_node_index_ddl_with_graph(
    node: &NodeSchema,
    dialect: &str,
    graph_name: Option<&str>,
) -> Result<Vec<String>> {
    let ddl_dialect = ensure_ddl_supported(dialect, DdlOp::CreateIndex)?;
    let mut statements = Vec::new();
    let primary_label = node.primary_label();

    match ddl_dialect {
        DdlDialect::Memgraph => {
            for field in node.fields.values() {
                if is_pure_index_field(field) {
                    if field.index_type == Some(IndexType::Vector) {
                        let (dims, metric, custom_name) = if let Some(ref vc) = field.vector_config
                        {
                            (
                                vc.dimensions,
                                vc.similarity.metric_for(ddl_dialect),
                                vc.index_name.clone(),
                            )
                        } else {
                            (
                                DEFAULT_VECTOR_DIMENSIONS,
                                VectorSimilarity::Cosine.metric_for(ddl_dialect),
                                None,
                            )
                        };
                        let idx_name = custom_name.unwrap_or_else(|| {
                            canonical_vector_index_name(primary_label, &field.name, ddl_dialect)
                        });
                        statements.push(format!(
                            "CREATE VECTOR INDEX {idx_name} ON :{primary_label}({}) WITH CONFIG {{\"dimension\": {dims}, \"capacity\": {DEFAULT_MEMGRAPH_VECTOR_CAPACITY}, \"metric\": \"{metric}\"}};",
                            field.name
                        ));
                    } else {
                        statements
                            .push(format!("CREATE INDEX ON :{primary_label}({});", field.name));
                    }
                }
            }
            for ft in &node.fulltext_indexes {
                let idx_name = if ft.name.is_empty() {
                    canonical_fulltext_index_name(primary_label, &ft.properties, ddl_dialect)
                } else {
                    ft.name.clone()
                };
                let props_str = ft.properties.join(", ");
                statements.push(format!(
                    "CREATE TEXT INDEX {idx_name} ON :{primary_label}({props_str});"
                ));
            }
        }
        DdlDialect::DuckDb => {
            let table = pgq_vertex_table_name(primary_label);
            let q_table = escape_sql_ident(&table);
            for field in node.fields.values() {
                if is_pure_index_field(field) {
                    let q_col = escape_sql_ident(&field.name);
                    if field.index_type == Some(IndexType::Vector) {
                        let (metric, custom_name) = if let Some(ref vc) = field.vector_config {
                            (vc.similarity.metric_for(ddl_dialect), vc.index_name.clone())
                        } else {
                            (VectorSimilarity::Cosine.metric_for(ddl_dialect), None)
                        };
                        let idx_name = custom_name.unwrap_or_else(|| {
                            canonical_vector_index_name(primary_label, &field.name, ddl_dialect)
                        });
                        statements.push(format!(
                            "CREATE INDEX IF NOT EXISTS {idx_name} ON {q_table} USING HNSW ({q_col}) WITH (metric = '{metric}');"
                        ));
                    } else {
                        let idx_name = format!("idx_{table}_{}", field.name);
                        statements.push(format!(
                            "CREATE INDEX IF NOT EXISTS {idx_name} ON {q_table} ({q_col});"
                        ));
                    }
                }
            }
            for ft in &node.fulltext_indexes {
                let pk = node.primary_key.as_deref().unwrap_or("id");
                let props_str = ft
                    .properties
                    .iter()
                    .map(|p| format!("'{p}'"))
                    .collect::<Vec<_>>()
                    .join(", ");
                statements.push(format!(
                    "PRAGMA create_fts_index('{table}', '{pk}', {props_str}, overwrite=1);"
                ));
            }
        }
        DdlDialect::FalkorDb => {
            for field in node.fields.values() {
                if is_pure_index_field(field) {
                    if field.index_type == Some(IndexType::Vector) {
                        let (dims, sim) = if let Some(ref vc) = field.vector_config {
                            (vc.dimensions, vc.similarity.metric_for(ddl_dialect))
                        } else {
                            (
                                DEFAULT_VECTOR_DIMENSIONS,
                                VectorSimilarity::Cosine.metric_for(ddl_dialect),
                            )
                        };
                        statements.push(format!(
                            "CREATE VECTOR INDEX FOR (n:{primary_label}) ON (n.{}) OPTIONS {{dimension: {dims}, similarityFunction: '{sim}'}}",
                            field.name
                        ));
                    } else {
                        statements.push(format!(
                            "CREATE INDEX FOR (n:{primary_label}) ON (n.{})",
                            field.name
                        ));
                    }
                }
            }
            for ft in &node.fulltext_indexes {
                let props_str = ft
                    .properties
                    .iter()
                    .map(|p| format!("n.{p}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                statements.push(format!(
                    "CREATE FULLTEXT INDEX FOR (n:{primary_label}) ON ({props_str})"
                ));
            }
        }
        DdlDialect::Age => {
            let target_graph = graph_name.unwrap_or(DEFAULT_AGE_GRAPH);
            if !is_valid_age_graph_name(target_graph) {
                return Err(Error::EmissionError(format!(
                    "Invalid Apache AGE graph name '{target_graph}': must be 1-63 alphanumeric/underscore characters starting with a letter or underscore"
                )));
            }
            let has_vector = node
                .fields
                .values()
                .any(|f| f.index_type == Some(IndexType::Vector));
            let has_fulltext = !node.fulltext_indexes.is_empty();
            let has_plain_index = node
                .fields
                .values()
                .any(|f| is_pure_index_field(f) && f.index_type != Some(IndexType::Vector));
            if has_vector {
                return Err(Error::UnsupportedFeature {
                    dialect: "Apache AGE".to_string(),
                    feature: format!(
                        "vector indexes on '{primary_label}'. Apache AGE stores properties in agtype, so there is no vector column to index"
                    ),
                });
            }
            if !has_fulltext {
                if has_plain_index {
                    return Err(Error::UnsupportedDialect {
                        dialect: "Apache AGE".to_string(),
                        feature: format!(
                            "Cypher 'CREATE INDEX' queries. Indexes and constraints in Apache AGE must be defined directly on the underlying PostgreSQL relational tables (e.g. CREATE INDEX ON \"{target_graph}\".\"{primary_label}\" USING gin (properties))."
                        ),
                    });
                }
                return Ok(statements);
            }
            for ft in &node.fulltext_indexes {
                let idx_name = if ft.name.is_empty() {
                    canonical_fulltext_index_name(primary_label, &ft.properties, ddl_dialect)
                } else {
                    ft.name.clone()
                };
                let analyzer = match ft.analyzer.as_deref() {
                    Some("standard") | None | Some("") => "english",
                    Some(other) => other,
                };
                let expr = ft
                    .properties
                    .iter()
                    .map(|p| format!("(properties->>'{p}'::text)"))
                    .collect::<Vec<_>>()
                    .join(" || ' ' || ");
                statements.push(format!(
                    "CREATE INDEX IF NOT EXISTS {idx_name} ON \"{target_graph}\".\"{primary_label}\" USING gin (to_tsvector('{analyzer}', {expr}));"
                ));
            }
        }
        DdlDialect::Sql => {
            let table = pgq_vertex_table_name(primary_label);
            let q_table = escape_sql_ident(&table);
            for field in node.fields.values() {
                if is_pure_index_field(field) {
                    let q_col = escape_sql_ident(&field.name);
                    if field.index_type == Some(IndexType::Vector) {
                        let (opclass, custom_name) = if let Some(ref vc) = field.vector_config {
                            (vc.similarity.metric_for(ddl_dialect), vc.index_name.clone())
                        } else {
                            (VectorSimilarity::Cosine.metric_for(ddl_dialect), None)
                        };
                        let idx_name = custom_name.unwrap_or_else(|| {
                            canonical_vector_index_name(primary_label, &field.name, ddl_dialect)
                        });
                        statements.push(format!(
                            "CREATE INDEX IF NOT EXISTS {idx_name} ON {q_table} USING hnsw ({q_col} {opclass});"
                        ));
                    } else {
                        let idx_name = format!("idx_{table}_{}", field.name);
                        statements.push(format!(
                            "CREATE INDEX IF NOT EXISTS {idx_name} ON {q_table} ({q_col});"
                        ));
                    }
                }
            }
            for ft in &node.fulltext_indexes {
                let idx_name = if ft.name.is_empty() {
                    canonical_fulltext_index_name(primary_label, &ft.properties, ddl_dialect)
                } else {
                    ft.name.clone()
                };
                let analyzer = match ft.analyzer.as_deref() {
                    Some("standard") | None | Some("") => "english",
                    Some(other) => other,
                };
                let expr = ft
                    .properties
                    .iter()
                    .map(|p| escape_sql_ident(p))
                    .collect::<Vec<_>>()
                    .join(" || ' ' || ");
                statements.push(format!(
                    "CREATE INDEX IF NOT EXISTS {idx_name} ON {q_table} USING gin (to_tsvector('{analyzer}', {expr}));"
                ));
            }
        }
        DdlDialect::Cypher => {
            for field in node.fields.values() {
                if is_pure_index_field(field) {
                    let i_name = field
                        .vector_config
                        .as_ref()
                        .and_then(|vc| vc.index_name.clone())
                        .unwrap_or_else(|| {
                            if field.index_type == Some(IndexType::Vector) {
                                canonical_vector_index_name(primary_label, &field.name, ddl_dialect)
                            } else {
                                cypher_index_name(primary_label, &field.name)
                            }
                        });
                    let index_name = escape_cypher_ident(&i_name);
                    let label = escape_cypher_ident(primary_label);
                    let prop = escape_cypher_ident(&field.name);
                    match field.index_type {
                        Some(IndexType::Text) => {
                            statements.push(format!(
                                "CREATE TEXT INDEX {index_name} IF NOT EXISTS FOR (n:{label}) ON (n.{prop})"
                            ));
                        }
                        Some(IndexType::Point) => {
                            statements.push(format!(
                                "CREATE POINT INDEX {index_name} IF NOT EXISTS FOR (n:{label}) ON (n.{prop})"
                            ));
                        }
                        Some(IndexType::Vector) => {
                            let (dims, sim) = if let Some(ref vc) = field.vector_config {
                                (vc.dimensions, vc.similarity.metric_for(ddl_dialect))
                            } else {
                                (
                                    DEFAULT_VECTOR_DIMENSIONS,
                                    VectorSimilarity::Cosine.metric_for(ddl_dialect),
                                )
                            };
                            statements.push(format!(
                                "CREATE VECTOR INDEX {index_name} IF NOT EXISTS FOR (n:{label}) ON (n.{prop}) OPTIONS {{indexConfig: {{`vector.dimensions`: {dims}, `vector.similarity_function`: '{sim}'}}}}"
                            ));
                        }
                        _ => {
                            statements.push(format!(
                                "CREATE INDEX {index_name} IF NOT EXISTS FOR (n:{label}) ON (n.{prop})"
                            ));
                        }
                    }
                }
            }
            for ft in &node.fulltext_indexes {
                let idx_name = if ft.name.is_empty() {
                    canonical_fulltext_index_name(primary_label, &ft.properties, ddl_dialect)
                } else {
                    ft.name.clone()
                };
                let props_str = ft
                    .properties
                    .iter()
                    .map(|p| format!("n.{}", escape_cypher_ident(p)))
                    .collect::<Vec<_>>()
                    .join(", ");
                let index_name = escape_cypher_ident(&idx_name);
                let label = escape_cypher_ident(primary_label);
                if let Some(ref analyzer) = ft.analyzer {
                    statements.push(format!(
                        "CREATE FULLTEXT INDEX {index_name} IF NOT EXISTS FOR (n:{label}) ON EACH [{props_str}] OPTIONS {{indexConfig: {{`fulltext.analyzer`: '{analyzer}'}}}}"
                    ));
                } else {
                    statements.push(format!(
                        "CREATE FULLTEXT INDEX {index_name} IF NOT EXISTS FOR (n:{label}) ON EACH [{props_str}]"
                    ));
                }
            }
        }
    }
    Ok(statements)
}

/// Emits CREATE INDEX DDL statements for a single relationship across dialects, using default graph targeting.
pub fn emit_rel_index_ddl(rel: &RelationshipSchema, dialect: &str) -> Result<Vec<String>> {
    emit_rel_index_ddl_with_graph(rel, dialect, None)
}

/// Emits CREATE INDEX DDL statements for a single relationship across dialects with an optional graph name.
pub fn emit_rel_index_ddl_with_graph(
    rel: &RelationshipSchema,
    dialect: &str,
    graph_name: Option<&str>,
) -> Result<Vec<String>> {
    let ddl_dialect = ensure_ddl_supported(dialect, DdlOp::CreateIndex)?;
    let mut statements = Vec::new();
    let type_name = &rel.type_name;

    match ddl_dialect {
        DdlDialect::Memgraph => {
            for field in rel.fields.values() {
                if is_pure_index_field(field) {
                    if field.index_type == Some(IndexType::Vector) {
                        let (dims, metric, custom_name) = if let Some(ref vc) = field.vector_config
                        {
                            (
                                vc.dimensions,
                                vc.similarity.metric_for(ddl_dialect),
                                vc.index_name.clone(),
                            )
                        } else {
                            (
                                DEFAULT_VECTOR_DIMENSIONS,
                                VectorSimilarity::Cosine.metric_for(ddl_dialect),
                                None,
                            )
                        };
                        let idx_name = custom_name.unwrap_or_else(|| {
                            canonical_vector_index_name(type_name, &field.name, ddl_dialect)
                        });
                        statements.push(format!(
                            "CREATE VECTOR EDGE INDEX {idx_name} ON :{}({}) WITH CONFIG {{\"dimension\": {dims}, \"capacity\": {DEFAULT_MEMGRAPH_VECTOR_CAPACITY}, \"metric\": \"{metric}\"}};",
                            escape_cypher_ident(type_name),
                            escape_cypher_ident(&field.name)
                        ));
                    } else {
                        statements.push(format!(
                            "CREATE EDGE INDEX ON :{}({});",
                            escape_cypher_ident(type_name),
                            escape_cypher_ident(&field.name)
                        ));
                    }
                }
            }
            for ft in &rel.fulltext_indexes {
                let idx_name = if ft.name.is_empty() {
                    canonical_fulltext_index_name(type_name, &ft.properties, ddl_dialect)
                } else {
                    ft.name.clone()
                };
                let props_str = ft.properties.join(", ");
                statements.push(format!(
                    "CREATE TEXT EDGE INDEX {idx_name} ON :{type_name}({props_str});"
                ));
            }
        }
        DdlDialect::DuckDb => {
            let table = pgq_edge_table_name(type_name);
            let q_table = escape_sql_ident(&table);
            for field in rel.fields.values() {
                if is_pure_index_field(field) {
                    let q_col = escape_sql_ident(&field.name);
                    if field.index_type == Some(IndexType::Vector) {
                        let (metric, custom_name) = if let Some(ref vc) = field.vector_config {
                            (vc.similarity.metric_for(ddl_dialect), vc.index_name.clone())
                        } else {
                            (VectorSimilarity::Cosine.metric_for(ddl_dialect), None)
                        };
                        let idx_name = custom_name.unwrap_or_else(|| {
                            canonical_vector_index_name(type_name, &field.name, ddl_dialect)
                        });
                        statements.push(format!(
                            "CREATE INDEX IF NOT EXISTS {idx_name} ON {q_table} USING HNSW ({q_col}) WITH (metric = '{metric}');"
                        ));
                    } else {
                        statements.push(format!(
                            "CREATE INDEX IF NOT EXISTS idx_{table}_{} ON {q_table} ({q_col});",
                            field.name
                        ));
                    }
                }
            }
            for ft in &rel.fulltext_indexes {
                let pk = rel.derived_primary_key()?.unwrap_or_else(|| {
                    let src_key = pgq_edge_source_key("id");
                    let dst_key = pgq_edge_destination_key("id");
                    resolve_edge_surrogate_key_name(rel, &src_key, &dst_key)
                });
                let props_str = ft
                    .properties
                    .iter()
                    .map(|p| format!("'{p}'"))
                    .collect::<Vec<_>>()
                    .join(", ");
                statements.push(format!(
                    "PRAGMA create_fts_index('{table}', '{pk}', {props_str}, overwrite=1);"
                ));
            }
        }
        DdlDialect::FalkorDb => {
            for field in rel.fields.values() {
                if is_pure_index_field(field) {
                    if field.index_type == Some(IndexType::Vector) {
                        let (dims, sim) = if let Some(ref vc) = field.vector_config {
                            (vc.dimensions, vc.similarity.metric_for(ddl_dialect))
                        } else {
                            (
                                DEFAULT_VECTOR_DIMENSIONS,
                                VectorSimilarity::Cosine.metric_for(ddl_dialect),
                            )
                        };
                        statements.push(format!(
                            "CREATE VECTOR INDEX FOR ()-[r:{}]-() ON (r.{}) OPTIONS {{dimension: {dims}, similarityFunction: '{sim}'}}",
                            escape_cypher_ident(type_name),
                            escape_cypher_ident(&field.name)
                        ));
                    } else {
                        statements.push(format!(
                            "CREATE INDEX FOR ()-[r:{}]-() ON (r.{})",
                            escape_cypher_ident(type_name),
                            escape_cypher_ident(&field.name)
                        ));
                    }
                }
            }
            for ft in &rel.fulltext_indexes {
                let props_str = ft
                    .properties
                    .iter()
                    .map(|p| format!("r.{p}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                statements.push(format!(
                    "CREATE FULLTEXT INDEX FOR ()-[r:{type_name}]-() ON ({props_str})"
                ));
            }
        }
        DdlDialect::Age => {
            let target_graph = graph_name.unwrap_or(DEFAULT_AGE_GRAPH);
            if !is_valid_age_graph_name(target_graph) {
                return Err(Error::EmissionError(format!(
                    "Invalid Apache AGE graph name '{target_graph}': must be 1-63 alphanumeric/underscore characters starting with a letter or underscore"
                )));
            }
            return Err(Error::UnsupportedDialect {
                dialect: "Apache AGE".to_string(),
                feature: format!(
                    "Cypher 'CREATE INDEX' queries on relationships. Indexes in Apache AGE must be defined directly on the underlying PostgreSQL relational tables (e.g. CREATE INDEX ON \"{target_graph}\".\"{type_name}\" ...)."
                ),
            });
        }
        DdlDialect::Sql => {
            let table = pgq_edge_table_name(type_name);
            let q_table = escape_sql_ident(&table);
            for field in rel.fields.values() {
                if is_pure_index_field(field) {
                    let q_col = escape_sql_ident(&field.name);
                    if field.index_type == Some(IndexType::Vector) {
                        let (opclass, custom_name) = if let Some(ref vc) = field.vector_config {
                            (vc.similarity.metric_for(ddl_dialect), vc.index_name.clone())
                        } else {
                            (VectorSimilarity::Cosine.metric_for(ddl_dialect), None)
                        };
                        let idx_name = custom_name.unwrap_or_else(|| {
                            canonical_vector_index_name(type_name, &field.name, ddl_dialect)
                        });
                        statements.push(format!(
                            "CREATE INDEX IF NOT EXISTS {idx_name} ON {q_table} USING hnsw ({q_col} {opclass});"
                        ));
                    } else {
                        statements.push(format!(
                            "CREATE INDEX IF NOT EXISTS idx_{table}_{} ON {q_table} ({q_col});",
                            field.name
                        ));
                    }
                }
            }
            for ft in &rel.fulltext_indexes {
                let idx_name = if ft.name.is_empty() {
                    canonical_fulltext_index_name(type_name, &ft.properties, ddl_dialect)
                } else {
                    ft.name.clone()
                };
                let analyzer = match ft.analyzer.as_deref() {
                    Some("standard") | None | Some("") => "english",
                    Some(other) => other,
                };
                let expr = ft
                    .properties
                    .iter()
                    .map(|p| escape_sql_ident(p))
                    .collect::<Vec<_>>()
                    .join(" || ' ' || ");
                statements.push(format!(
                    "CREATE INDEX IF NOT EXISTS {idx_name} ON {q_table} USING gin (to_tsvector('{analyzer}', {expr}));"
                ));
            }
        }
        DdlDialect::Cypher => {
            for field in rel.fields.values() {
                if is_pure_index_field(field) {
                    let i_name = field
                        .vector_config
                        .as_ref()
                        .and_then(|vc| vc.index_name.clone())
                        .unwrap_or_else(|| {
                            if field.index_type == Some(IndexType::Vector) {
                                canonical_vector_index_name(type_name, &field.name, ddl_dialect)
                            } else {
                                cypher_rel_index_name(type_name, &field.name)
                            }
                        });
                    if field.index_type == Some(IndexType::Vector) {
                        let (dims, sim) = if let Some(ref vc) = field.vector_config {
                            (vc.dimensions, vc.similarity.metric_for(ddl_dialect))
                        } else {
                            (
                                DEFAULT_VECTOR_DIMENSIONS,
                                VectorSimilarity::Cosine.metric_for(ddl_dialect),
                            )
                        };
                        statements.push(format!(
                            "CREATE VECTOR INDEX {} IF NOT EXISTS FOR ()-[r:{}]-() ON (r.{}) OPTIONS {{indexConfig: {{`vector.dimensions`: {dims}, `vector.similarity_function`: '{sim}'}}}}",
                            escape_cypher_ident(&i_name),
                            escape_cypher_ident(type_name),
                            escape_cypher_ident(&field.name)
                        ));
                    } else {
                        statements.push(format!(
                            "CREATE INDEX {} IF NOT EXISTS FOR ()-[r:{}]-() ON (r.{})",
                            escape_cypher_ident(&i_name),
                            escape_cypher_ident(type_name),
                            escape_cypher_ident(&field.name)
                        ));
                    }
                }
            }
            for ft in &rel.fulltext_indexes {
                let idx_name = if ft.name.is_empty() {
                    canonical_fulltext_index_name(type_name, &ft.properties, ddl_dialect)
                } else {
                    ft.name.clone()
                };
                let props_str = ft
                    .properties
                    .iter()
                    .map(|p| format!("r.{}", escape_cypher_ident(p)))
                    .collect::<Vec<_>>()
                    .join(", ");
                let index_name = escape_cypher_ident(&idx_name);
                let label = escape_cypher_ident(type_name);
                if let Some(ref analyzer) = ft.analyzer {
                    statements.push(format!(
                        "CREATE FULLTEXT INDEX {index_name} IF NOT EXISTS FOR ()-[r:{label}]-() ON EACH [{props_str}] OPTIONS {{indexConfig: {{`fulltext.analyzer`: '{analyzer}'}}}}"
                    ));
                } else {
                    statements.push(format!(
                        "CREATE FULLTEXT INDEX {index_name} IF NOT EXISTS FOR ()-[r:{label}]-() ON EACH [{props_str}]"
                    ));
                }
            }
        }
    }
    Ok(statements)
}

/// Emits CREATE CONSTRAINT DDL statements for a single node across dialects.
pub fn emit_node_constraint_ddl(
    node: &NodeSchema,
    dialect: &str,
    include_type_constraints: bool,
) -> Result<Vec<String>> {
    emit_node_constraint_ddl_with_graph(node, dialect, include_type_constraints, None)
}

/// Emits CREATE CONSTRAINT DDL statements for a single node across dialects with an optional graph name.
pub fn emit_node_constraint_ddl_with_graph(
    node: &NodeSchema,
    dialect: &str,
    include_type_constraints: bool,
    graph_name: Option<&str>,
) -> Result<Vec<String>> {
    if DdlDialect::parse_str(dialect) == Some(DdlDialect::Age)
        && !node.fields.values().any(|field| {
            field.unique
                || field.primary_key
                || field.emits_existence_constraint()
                || include_type_constraints
        })
    {
        // A plain label with no constraints is a no-op on Apache AGE.
        return Ok(Vec::new());
    }
    let ddl_dialect = ensure_ddl_supported(dialect, DdlOp::CreateConstraint)?;
    let mut statements = Vec::new();
    let primary_label = node.primary_label();

    match ddl_dialect {
        DdlDialect::FalkorDb => {
            return emit_falkordb_constraint_commands(
                node.fields.values(),
                FalkorEntityKind::Node,
                primary_label,
                graph_name,
                false,
            );
        }
        DdlDialect::Age => {
            let target_graph = graph_name.unwrap_or(DEFAULT_AGE_GRAPH);
            if !is_valid_age_graph_name(target_graph) {
                return Err(Error::EmissionError(format!(
                    "Invalid Apache AGE graph name '{target_graph}': must be 1-63 alphanumeric/underscore characters starting with a letter or underscore"
                )));
            }
            return Err(Error::UnsupportedDialect {
                dialect: "Apache AGE".to_string(),
                feature: format!(
                    "Cypher 'CREATE CONSTRAINT' queries. Indexes and constraints in Apache AGE must be defined directly on the underlying PostgreSQL relational tables (e.g. ALTER TABLE \"{target_graph}\".\"{primary_label}\" ADD CONSTRAINT ...)."
                ),
            });
        }
        DdlDialect::Memgraph => {
            for field in node.fields.values() {
                let db_name = &field.name;
                // Mirror the Cypher ordering: uniqueness before existence.
                if field.unique || field.primary_key {
                    statements.push(format!(
                        "CREATE CONSTRAINT ON (n:{primary_label}) ASSERT n.{db_name} IS UNIQUE;"
                    ));
                }
                if field.emits_existence_constraint() {
                    statements.push(format!(
                        "CREATE CONSTRAINT ON (n:{primary_label}) ASSERT EXISTS (n.{db_name});"
                    ));
                }
            }
        }
        DdlDialect::Sql => {
            let table = pgq_vertex_table_name(primary_label);
            for field in node.fields.values() {
                if field.unique && !field.primary_key {
                    let constraint = format!("uq_{table}_{}", field.name);
                    statements.push(pgq_add_unique_constraint_ddl(
                        &table,
                        &constraint,
                        &[field.name.as_str()],
                    ));
                }
            }
        }
        DdlDialect::DuckDb => {
            let table = pgq_vertex_table_name(primary_label);
            let q_table = escape_sql_ident(&table);
            for field in node.fields.values() {
                if field.unique && !field.primary_key {
                    let q_col = escape_sql_ident(&field.name);
                    statements.push(format!(
                        "CREATE UNIQUE INDEX IF NOT EXISTS uq_{table}_{} ON {q_table} ({q_col});",
                        field.name
                    ));
                }
            }
        }
        DdlDialect::Cypher => {
            for field in node.fields.values() {
                let db_name = &field.name;
                // Emit UNIQUE before NOT NULL so Community still gets uniqueness
                // when the Enterprise-only existence constraint is rejected.
                let label = escape_cypher_ident(primary_label);
                let prop = escape_cypher_ident(db_name);
                if field.unique || field.primary_key {
                    let c_name = cypher_constraint_name(primary_label, db_name, "unique");
                    statements.push(format!(
                        "CREATE CONSTRAINT {} IF NOT EXISTS FOR (n:{label}) REQUIRE n.{prop} IS UNIQUE",
                        escape_cypher_ident(&c_name)
                    ));
                }
                if field.emits_existence_constraint() {
                    let c_name = cypher_constraint_name(primary_label, db_name, "not_null");
                    statements.push(format!(
                        "CREATE CONSTRAINT {} IF NOT EXISTS FOR (n:{label}) REQUIRE n.{prop} IS NOT NULL",
                        escape_cypher_ident(&c_name)
                    ));
                }
                if include_type_constraints {
                    let neo4j_type = field_type_to_neo4j(&field.field_type);
                    let t_name = cypher_constraint_name(primary_label, db_name, "type");
                    statements.push(format!(
                        "CREATE CONSTRAINT {} IF NOT EXISTS FOR (n:{label}) REQUIRE n.{prop} :: {neo4j_type}",
                        escape_cypher_ident(&t_name)
                    ));
                }
            }
        }
    }
    Ok(statements)
}

/// Emits CREATE CONSTRAINT DDL statements for a single relationship across dialects.
pub fn emit_rel_constraint_ddl(
    rel: &RelationshipSchema,
    dialect: &str,
    include_type_constraints: bool,
) -> Result<Vec<String>> {
    emit_rel_constraint_ddl_with_graph(rel, dialect, include_type_constraints, None)
}

/// Emits CREATE CONSTRAINT DDL statements for a single relationship across dialects with an optional graph name.
pub fn emit_rel_constraint_ddl_with_graph(
    rel: &RelationshipSchema,
    dialect: &str,
    include_type_constraints: bool,
    graph_name: Option<&str>,
) -> Result<Vec<String>> {
    if DdlDialect::parse_str(dialect) == Some(DdlDialect::Age)
        && !rel.fields.values().any(|field| {
            field.unique
                || field.primary_key
                || field.emits_existence_constraint()
                || include_type_constraints
        })
    {
        // A relationship type with no constraints is a no-op on Apache AGE.
        return Ok(Vec::new());
    }
    let ddl_dialect = ensure_ddl_supported(dialect, DdlOp::CreateConstraint)?;
    let mut statements = Vec::new();
    let type_name = &rel.type_name;

    match ddl_dialect {
        DdlDialect::FalkorDb => {
            return emit_falkordb_constraint_commands(
                rel.fields.values(),
                FalkorEntityKind::Relationship,
                type_name,
                graph_name,
                false,
            );
        }
        DdlDialect::Age => {
            let target_graph = graph_name.unwrap_or(DEFAULT_AGE_GRAPH);
            if !is_valid_age_graph_name(target_graph) {
                return Err(Error::EmissionError(format!(
                    "Invalid Apache AGE graph name '{target_graph}': must be 1-63 alphanumeric/underscore characters starting with a letter or underscore"
                )));
            }
            return Err(Error::UnsupportedDialect {
                dialect: "Apache AGE".to_string(),
                feature: format!(
                    "Cypher 'CREATE CONSTRAINT' queries on relationships. Constraints in Apache AGE must be defined directly on the underlying PostgreSQL relational tables (e.g. ALTER TABLE \"{target_graph}\".\"{type_name}\" ADD CONSTRAINT ...)."
                ),
            });
        }
        DdlDialect::Memgraph => {
            // Memgraph does not support edge constraints; no-op.
        }
        DdlDialect::Sql => {
            let table = pgq_edge_table_name(type_name);
            for field in rel.fields.values() {
                if field.unique && !field.primary_key {
                    let constraint = format!("uq_{table}_{}", field.name);
                    statements.push(pgq_add_unique_constraint_ddl(
                        &table,
                        &constraint,
                        &[field.name.as_str()],
                    ));
                }
            }
        }
        DdlDialect::DuckDb => {
            let table = pgq_edge_table_name(type_name);
            let q_table = escape_sql_ident(&table);
            for field in rel.fields.values() {
                if field.unique && !field.primary_key {
                    let q_col = escape_sql_ident(&field.name);
                    statements.push(format!(
                        "CREATE UNIQUE INDEX IF NOT EXISTS uq_{table}_{} ON {q_table} ({q_col});",
                        field.name
                    ));
                }
            }
        }
        DdlDialect::Cypher => {
            for field in rel.fields.values() {
                let db_name = &field.name;
                // Emit UNIQUE before NOT NULL so Community still gets uniqueness
                // when the Enterprise-only existence constraint is rejected.
                let label = escape_cypher_ident(type_name);
                let prop = escape_cypher_ident(db_name);
                if field.unique || field.primary_key {
                    let c_name = cypher_rel_constraint_name(type_name, db_name, "unique");
                    statements.push(format!(
                        "CREATE CONSTRAINT {} IF NOT EXISTS FOR ()-[r:{label}]-() REQUIRE r.{prop} IS UNIQUE",
                        escape_cypher_ident(&c_name)
                    ));
                }
                if field.emits_existence_constraint() {
                    let c_name = cypher_rel_constraint_name(type_name, db_name, "not_null");
                    statements.push(format!(
                        "CREATE CONSTRAINT {} IF NOT EXISTS FOR ()-[r:{label}]-() REQUIRE r.{prop} IS NOT NULL",
                        escape_cypher_ident(&c_name)
                    ));
                }
                if include_type_constraints {
                    let neo4j_type = field_type_to_neo4j(&field.field_type);
                    let t_name = cypher_rel_constraint_name(type_name, db_name, "type");
                    statements.push(format!(
                        "CREATE CONSTRAINT {} IF NOT EXISTS FOR ()-[r:{label}]-() REQUIRE r.{prop} :: {neo4j_type}",
                        escape_cypher_ident(&t_name)
                    ));
                }
            }
        }
    }
    Ok(statements)
}

/// Emits DROP INDEX DDL statements for a single node across dialects.
pub fn emit_node_drop_index_ddl(node: &NodeSchema, dialect: &str) -> Result<Vec<String>> {
    emit_node_drop_index_ddl_with_graph(node, dialect, None)
}

/// Emits DROP INDEX DDL statements for a single node across dialects with an optional graph name.
pub fn emit_node_drop_index_ddl_with_graph(
    node: &NodeSchema,
    dialect: &str,
    graph_name: Option<&str>,
) -> Result<Vec<String>> {
    let ddl_dialect = ensure_ddl_supported(dialect, DdlOp::DropIndex)?;
    let mut statements = Vec::new();
    let primary_label = node.primary_label();

    match ddl_dialect {
        DdlDialect::Memgraph => {
            for field in node.fields.values() {
                if is_pure_index_field(field) {
                    if field.index_type == Some(IndexType::Vector) {
                        let idx_name = field
                            .vector_config
                            .as_ref()
                            .and_then(|vc| vc.index_name.clone())
                            .unwrap_or_else(|| {
                                canonical_vector_index_name(primary_label, &field.name, ddl_dialect)
                            });
                        statements.push(format!("DROP VECTOR INDEX {idx_name};"));
                    } else {
                        statements.push(format!("DROP INDEX ON :{primary_label}({});", field.name));
                    }
                }
            }
            for ft in &node.fulltext_indexes {
                let idx_name = if ft.name.is_empty() {
                    canonical_fulltext_index_name(primary_label, &ft.properties, ddl_dialect)
                } else {
                    ft.name.clone()
                };
                statements.push(format!("DROP TEXT INDEX {idx_name};"));
            }
        }
        DdlDialect::DuckDb => {
            let table = pgq_vertex_table_name(primary_label);
            for field in node.fields.values() {
                if is_pure_index_field(field) {
                    let idx_name = field
                        .vector_config
                        .as_ref()
                        .and_then(|vc| vc.index_name.clone())
                        .unwrap_or_else(|| {
                            if field.index_type == Some(IndexType::Vector) {
                                canonical_vector_index_name(primary_label, &field.name, ddl_dialect)
                            } else {
                                format!("idx_{table}_{}", field.name)
                            }
                        });
                    statements.push(format!("DROP INDEX IF EXISTS {idx_name};"));
                }
            }
            for _ in &node.fulltext_indexes {
                statements.push(format!("PRAGMA drop_fts_index('{table}');"));
            }
        }
        DdlDialect::FalkorDb => {
            for field in node.fields.values() {
                if is_pure_index_field(field) {
                    if field.index_type == Some(IndexType::Vector) {
                        statements.push(format!(
                            "DROP VECTOR INDEX FOR (n:{primary_label}) ON (n.{})",
                            field.name
                        ));
                    } else {
                        statements.push(format!(
                            "DROP INDEX FOR (n:{primary_label}) ON (n.{})",
                            field.name
                        ));
                    }
                }
            }
            for ft in &node.fulltext_indexes {
                let props_str = ft
                    .properties
                    .iter()
                    .map(|p| format!("n.{p}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                statements.push(format!(
                    "DROP FULLTEXT INDEX FOR (n:{primary_label}) ON ({props_str})"
                ));
            }
        }
        DdlDialect::Age => {
            let target_graph = graph_name.unwrap_or(DEFAULT_AGE_GRAPH);
            if !is_valid_age_graph_name(target_graph) {
                return Err(Error::EmissionError(format!(
                    "Invalid Apache AGE graph name '{target_graph}': must be 1-63 alphanumeric/underscore characters starting with a letter or underscore"
                )));
            }
            let has_vector = node
                .fields
                .values()
                .any(|f| f.index_type == Some(IndexType::Vector));
            let has_fulltext = !node.fulltext_indexes.is_empty();
            if has_vector {
                return Err(Error::UnsupportedFeature {
                    dialect: "Apache AGE".to_string(),
                    feature: format!(
                        "vector indexes on '{primary_label}'. Apache AGE stores properties in agtype, so there is no vector column to index"
                    ),
                });
            }
            if !has_fulltext {
                return Ok(statements);
            }
            for ft in &node.fulltext_indexes {
                let idx_name = if ft.name.is_empty() {
                    canonical_fulltext_index_name(primary_label, &ft.properties, ddl_dialect)
                } else {
                    ft.name.clone()
                };
                statements.push(format!(
                    "DROP INDEX IF EXISTS \"{target_graph}\".{idx_name};"
                ));
            }
        }
        DdlDialect::Sql => {
            let table = pgq_vertex_table_name(primary_label);
            for field in node.fields.values() {
                if is_pure_index_field(field) {
                    let idx_name = field
                        .vector_config
                        .as_ref()
                        .and_then(|vc| vc.index_name.clone())
                        .unwrap_or_else(|| {
                            if field.index_type == Some(IndexType::Vector) {
                                canonical_vector_index_name(primary_label, &field.name, ddl_dialect)
                            } else {
                                format!("idx_{table}_{}", field.name)
                            }
                        });
                    statements.push(format!("DROP INDEX IF EXISTS {idx_name};"));
                }
            }
            for ft in &node.fulltext_indexes {
                let idx_name = if ft.name.is_empty() {
                    canonical_fulltext_index_name(primary_label, &ft.properties, ddl_dialect)
                } else {
                    ft.name.clone()
                };
                statements.push(format!("DROP INDEX IF EXISTS {idx_name};"));
            }
        }
        DdlDialect::Cypher => {
            for field in node.fields.values() {
                if is_pure_index_field(field) {
                    let i_name = field
                        .vector_config
                        .as_ref()
                        .and_then(|vc| vc.index_name.clone())
                        .unwrap_or_else(|| {
                            if field.index_type == Some(IndexType::Vector) {
                                canonical_vector_index_name(primary_label, &field.name, ddl_dialect)
                            } else {
                                cypher_index_name(primary_label, &field.name)
                            }
                        });
                    statements.push(format!(
                        "DROP INDEX {} IF EXISTS",
                        escape_cypher_ident(&i_name)
                    ));
                }
            }
            for ft in &node.fulltext_indexes {
                let idx_name = if ft.name.is_empty() {
                    canonical_fulltext_index_name(primary_label, &ft.properties, ddl_dialect)
                } else {
                    ft.name.clone()
                };
                statements.push(format!(
                    "DROP INDEX {} IF EXISTS",
                    escape_cypher_ident(&idx_name)
                ));
            }
        }
    }
    Ok(statements)
}

/// Emits DROP INDEX DDL statements for a single relationship across dialects.
pub fn emit_rel_drop_index_ddl(rel: &RelationshipSchema, dialect: &str) -> Result<Vec<String>> {
    emit_rel_drop_index_ddl_with_graph(rel, dialect, None)
}

/// Emits DROP INDEX DDL statements for a single relationship across dialects with an optional graph name.
pub fn emit_rel_drop_index_ddl_with_graph(
    rel: &RelationshipSchema,
    dialect: &str,
    graph_name: Option<&str>,
) -> Result<Vec<String>> {
    let ddl_dialect = ensure_ddl_supported(dialect, DdlOp::DropIndex)?;
    let mut statements = Vec::new();
    let type_name = &rel.type_name;

    match ddl_dialect {
        DdlDialect::Memgraph => {
            for field in rel.fields.values() {
                if is_pure_index_field(field) {
                    if field.index_type == Some(IndexType::Vector) {
                        let idx_name = field
                            .vector_config
                            .as_ref()
                            .and_then(|vc| vc.index_name.clone())
                            .unwrap_or_else(|| {
                                canonical_vector_index_name(type_name, &field.name, ddl_dialect)
                            });
                        statements.push(format!("DROP VECTOR INDEX {idx_name};"));
                    } else {
                        statements.push(format!(
                            "DROP EDGE INDEX ON :{}({});",
                            escape_cypher_ident(type_name),
                            escape_cypher_ident(&field.name)
                        ));
                    }
                }
            }
            for ft in &rel.fulltext_indexes {
                let idx_name = if ft.name.is_empty() {
                    canonical_fulltext_index_name(type_name, &ft.properties, ddl_dialect)
                } else {
                    ft.name.clone()
                };
                statements.push(format!("DROP TEXT INDEX {idx_name};"));
            }
        }
        DdlDialect::DuckDb => {
            let table = pgq_edge_table_name(type_name);
            for field in rel.fields.values() {
                if is_pure_index_field(field) {
                    let idx_name = field
                        .vector_config
                        .as_ref()
                        .and_then(|vc| vc.index_name.clone())
                        .unwrap_or_else(|| {
                            if field.index_type == Some(IndexType::Vector) {
                                canonical_vector_index_name(type_name, &field.name, ddl_dialect)
                            } else {
                                format!("idx_{table}_{}", field.name)
                            }
                        });
                    statements.push(format!("DROP INDEX IF EXISTS {idx_name};"));
                }
            }
            for _ in &rel.fulltext_indexes {
                statements.push(format!("PRAGMA drop_fts_index('{table}');"));
            }
        }
        DdlDialect::FalkorDb => {
            for field in rel.fields.values() {
                if is_pure_index_field(field) {
                    if field.index_type == Some(IndexType::Vector) {
                        statements.push(format!(
                            "DROP VECTOR INDEX FOR ()-[r:{}]-() ON (r.{})",
                            escape_cypher_ident(type_name),
                            escape_cypher_ident(&field.name)
                        ));
                    } else {
                        statements.push(format!(
                            "DROP INDEX FOR ()-[r:{}]-() ON (r.{})",
                            escape_cypher_ident(type_name),
                            escape_cypher_ident(&field.name)
                        ));
                    }
                }
            }
            for ft in &rel.fulltext_indexes {
                let props_str = ft
                    .properties
                    .iter()
                    .map(|p| format!("r.{p}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                statements.push(format!(
                    "DROP FULLTEXT INDEX FOR ()-[r:{type_name}]-() ON ({props_str})"
                ));
            }
        }
        DdlDialect::Age => {
            let target_graph = graph_name.unwrap_or(DEFAULT_AGE_GRAPH);
            if !is_valid_age_graph_name(target_graph) {
                return Err(Error::EmissionError(format!(
                    "Invalid Apache AGE graph name '{target_graph}': must be 1-63 alphanumeric/underscore characters starting with a letter or underscore"
                )));
            }
            return Err(Error::UnsupportedDialect {
                dialect: "Apache AGE".to_string(),
                feature: format!(
                    "Cypher 'DROP INDEX' queries on relationships. Indexes in Apache AGE must be defined directly on the underlying PostgreSQL relational tables (e.g. DROP INDEX ON \"{target_graph}\".\"{type_name}\" or DROP INDEX \"{target_graph}\".<index_name>)."
                ),
            });
        }
        DdlDialect::Sql => {
            let table = pgq_edge_table_name(type_name);
            for field in rel.fields.values() {
                if is_pure_index_field(field) {
                    let idx_name = field
                        .vector_config
                        .as_ref()
                        .and_then(|vc| vc.index_name.clone())
                        .unwrap_or_else(|| {
                            if field.index_type == Some(IndexType::Vector) {
                                canonical_vector_index_name(type_name, &field.name, ddl_dialect)
                            } else {
                                format!("idx_{table}_{}", field.name)
                            }
                        });
                    statements.push(format!("DROP INDEX IF EXISTS {idx_name};"));
                }
            }
            for ft in &rel.fulltext_indexes {
                let idx_name = if ft.name.is_empty() {
                    canonical_fulltext_index_name(type_name, &ft.properties, ddl_dialect)
                } else {
                    ft.name.clone()
                };
                statements.push(format!("DROP INDEX IF EXISTS {idx_name};"));
            }
        }
        DdlDialect::Cypher => {
            for field in rel.fields.values() {
                if is_pure_index_field(field) {
                    let i_name = field
                        .vector_config
                        .as_ref()
                        .and_then(|vc| vc.index_name.clone())
                        .unwrap_or_else(|| {
                            if field.index_type == Some(IndexType::Vector) {
                                canonical_vector_index_name(type_name, &field.name, ddl_dialect)
                            } else {
                                cypher_rel_index_name(type_name, &field.name)
                            }
                        });
                    statements.push(format!(
                        "DROP INDEX {} IF EXISTS",
                        escape_cypher_ident(&i_name)
                    ));
                }
            }
            for ft in &rel.fulltext_indexes {
                let idx_name = if ft.name.is_empty() {
                    canonical_fulltext_index_name(type_name, &ft.properties, ddl_dialect)
                } else {
                    ft.name.clone()
                };
                statements.push(format!("DROP INDEX {idx_name} IF EXISTS"));
            }
        }
    }
    Ok(statements)
}

/// Emits DROP CONSTRAINT DDL statements for a single node across dialects.
pub fn emit_node_drop_constraint_ddl(
    node: &NodeSchema,
    dialect: &str,
    include_type_constraints: bool,
) -> Result<Vec<String>> {
    emit_node_drop_constraint_ddl_with_graph(node, dialect, include_type_constraints, None)
}

/// Emits DROP CONSTRAINT DDL statements for a single node across dialects with an optional graph name.
pub fn emit_node_drop_constraint_ddl_with_graph(
    node: &NodeSchema,
    dialect: &str,
    include_type_constraints: bool,
    graph_name: Option<&str>,
) -> Result<Vec<String>> {
    let ddl_dialect = ensure_ddl_supported(dialect, DdlOp::DropConstraint)?;
    let mut statements = Vec::new();
    let primary_label = node.primary_label();

    match ddl_dialect {
        DdlDialect::FalkorDb => {
            return emit_falkordb_constraint_commands(
                node.fields.values(),
                FalkorEntityKind::Node,
                primary_label,
                graph_name,
                true,
            );
        }
        DdlDialect::Age => {
            let target_graph = graph_name.unwrap_or(DEFAULT_AGE_GRAPH);
            if !is_valid_age_graph_name(target_graph) {
                return Err(Error::EmissionError(format!(
                    "Invalid Apache AGE graph name '{target_graph}': must be 1-63 alphanumeric/underscore characters starting with a letter or underscore"
                )));
            }
            return Err(Error::UnsupportedDialect {
                dialect: "Apache AGE".to_string(),
                feature: format!(
                    "Cypher 'DROP CONSTRAINT' queries. Indexes and constraints in Apache AGE must be defined directly on the underlying PostgreSQL relational tables (e.g. ALTER TABLE \"{target_graph}\".\"{primary_label}\" DROP CONSTRAINT ...)."
                ),
            });
        }
        DdlDialect::Memgraph => {
            for field in node.fields.values() {
                let db_name = &field.name;
                // Mirror creation order: uniqueness before existence.
                if field.unique || field.primary_key {
                    statements.push(format!(
                        "DROP CONSTRAINT ON (n:{primary_label}) ASSERT n.{db_name} IS UNIQUE;"
                    ));
                }
                if field.emits_existence_constraint() {
                    statements.push(format!(
                        "DROP CONSTRAINT ON (n:{primary_label}) ASSERT EXISTS (n.{db_name});"
                    ));
                }
            }
        }
        DdlDialect::Sql => {
            let table = pgq_vertex_table_name(primary_label);
            let q_table = escape_sql_ident(&table);
            for field in node.fields.values() {
                if field.unique && !field.primary_key {
                    statements.push(format!(
                        "ALTER TABLE {q_table} DROP CONSTRAINT IF EXISTS uq_{table}_{};",
                        field.name
                    ));
                }
            }
        }
        DdlDialect::DuckDb => {
            let table = pgq_vertex_table_name(primary_label);
            for field in node.fields.values() {
                if field.unique && !field.primary_key {
                    statements.push(format!("DROP INDEX IF EXISTS uq_{table}_{};", field.name));
                }
            }
        }
        DdlDialect::Cypher => {
            for field in node.fields.values() {
                let db_name = &field.name;
                // Mirror creation order: DROP UNIQUE before DROP NOT NULL.
                if field.unique || field.primary_key {
                    let c_name = cypher_constraint_name(primary_label, db_name, "unique");
                    statements.push(format!("DROP CONSTRAINT {c_name} IF EXISTS"));
                }
                if field.emits_existence_constraint() {
                    let c_name = cypher_constraint_name(primary_label, db_name, "not_null");
                    statements.push(format!("DROP CONSTRAINT {c_name} IF EXISTS"));
                }
                if include_type_constraints {
                    let t_name = cypher_constraint_name(primary_label, db_name, "type");
                    statements.push(format!("DROP CONSTRAINT {t_name} IF EXISTS"));
                }
            }
        }
    }
    Ok(statements)
}

/// Emits DROP CONSTRAINT DDL statements for a single relationship across dialects.
pub fn emit_rel_drop_constraint_ddl(
    rel: &RelationshipSchema,
    dialect: &str,
    include_type_constraints: bool,
) -> Result<Vec<String>> {
    emit_rel_drop_constraint_ddl_with_graph(rel, dialect, include_type_constraints, None)
}

/// Emits DROP CONSTRAINT DDL statements for a single relationship across dialects with an optional graph name.
pub fn emit_rel_drop_constraint_ddl_with_graph(
    rel: &RelationshipSchema,
    dialect: &str,
    include_type_constraints: bool,
    graph_name: Option<&str>,
) -> Result<Vec<String>> {
    let ddl_dialect = ensure_ddl_supported(dialect, DdlOp::DropConstraint)?;
    let mut statements = Vec::new();
    let type_name = &rel.type_name;

    match ddl_dialect {
        DdlDialect::FalkorDb => {
            return emit_falkordb_constraint_commands(
                rel.fields.values(),
                FalkorEntityKind::Relationship,
                type_name,
                graph_name,
                true,
            );
        }
        DdlDialect::Age => {
            let target_graph = graph_name.unwrap_or(DEFAULT_AGE_GRAPH);
            if !is_valid_age_graph_name(target_graph) {
                return Err(Error::EmissionError(format!(
                    "Invalid Apache AGE graph name '{target_graph}': must be 1-63 alphanumeric/underscore characters starting with a letter or underscore"
                )));
            }
            return Err(Error::UnsupportedDialect {
                dialect: "Apache AGE".to_string(),
                feature: format!(
                    "Cypher 'DROP CONSTRAINT' queries on relationships. Constraints in Apache AGE must be defined directly on the underlying PostgreSQL relational tables (e.g. ALTER TABLE \"{target_graph}\".\"{type_name}\" DROP CONSTRAINT ...)."
                ),
            });
        }
        DdlDialect::Memgraph => {
            // Memgraph does not support edge constraints; no-op.
        }
        DdlDialect::Sql => {
            let table = pgq_edge_table_name(type_name);
            let q_table = escape_sql_ident(&table);
            for field in rel.fields.values() {
                if field.unique && !field.primary_key {
                    statements.push(format!(
                        "ALTER TABLE {q_table} DROP CONSTRAINT IF EXISTS uq_{table}_{};",
                        field.name
                    ));
                }
            }
        }
        DdlDialect::DuckDb => {
            let table = pgq_edge_table_name(type_name);
            for field in rel.fields.values() {
                if field.unique && !field.primary_key {
                    statements.push(format!("DROP INDEX IF EXISTS uq_{table}_{};", field.name));
                }
            }
        }
        DdlDialect::Cypher => {
            for field in rel.fields.values() {
                let db_name = &field.name;
                // Mirror creation order: DROP UNIQUE before DROP NOT NULL.
                if field.unique || field.primary_key {
                    let c_name = cypher_rel_constraint_name(type_name, db_name, "unique");
                    statements.push(format!("DROP CONSTRAINT {c_name} IF EXISTS"));
                }
                if field.emits_existence_constraint() {
                    let c_name = cypher_rel_constraint_name(type_name, db_name, "not_null");
                    statements.push(format!("DROP CONSTRAINT {c_name} IF EXISTS"));
                }
                if include_type_constraints {
                    let t_name = cypher_rel_constraint_name(type_name, db_name, "type");
                    statements.push(format!("DROP CONSTRAINT {t_name} IF EXISTS"));
                }
            }
        }
    }
    Ok(statements)
}

#[cfg(test)]
mod tests {
    use super::{DdlDialect, DdlOp, ensure_ddl_supported};

    #[test]
    fn ensure_ddl_supported_routes_aliases_to_the_same_family() {
        for alias in ["cypher", "cypher_25", "opencypher", "neo4j"] {
            assert_eq!(
                ensure_ddl_supported(alias, DdlOp::CreateIndex).unwrap(),
                DdlDialect::Cypher
            );
        }
        for alias in ["sql", "postgres", "postgresql", "sql_pgq", "pgq"] {
            assert_eq!(
                ensure_ddl_supported(alias, DdlOp::CreateIndex).unwrap(),
                DdlDialect::Sql
            );
        }
        for alias in ["duckdb", "duckpgq", "duck_pgq"] {
            assert_eq!(
                ensure_ddl_supported(alias, DdlOp::CreateIndex).unwrap(),
                DdlDialect::DuckDb
            );
        }
        assert_eq!(
            ensure_ddl_supported("memgraph", DdlOp::CreateConstraint).unwrap(),
            DdlDialect::Memgraph
        );
        for alias in ["falkordb", "falkor"] {
            assert_eq!(
                ensure_ddl_supported(alias, DdlOp::CreateIndex).unwrap(),
                DdlDialect::FalkorDb
            );
            assert_eq!(
                ensure_ddl_supported(alias, DdlOp::CreateConstraint).unwrap(),
                DdlDialect::FalkorDb
            );
            assert_eq!(
                ensure_ddl_supported(alias, DdlOp::DropConstraint).unwrap(),
                DdlDialect::FalkorDb
            );
        }
        for alias in ["age", "apache_age", "postgres_age"] {
            assert_eq!(
                ensure_ddl_supported(alias, DdlOp::CreateIndex).unwrap(),
                DdlDialect::Age
            );
            assert!(ensure_ddl_supported(alias, DdlOp::CreateConstraint).is_err());
        }
    }

    #[test]
    fn ensure_ddl_supported_rejects_unknown_dialects() {
        for dialect in ["bogus", "gql", "iso_gql", ""] {
            let err = ensure_ddl_supported(dialect, DdlOp::CreateIndex)
                .expect_err("unknown DDL dialects must not fall back to Cypher");
            let message = err.to_string();
            assert!(
                message.contains("DDL generation"),
                "unexpected message for {dialect:?}: {message}"
            );
        }
    }
}
