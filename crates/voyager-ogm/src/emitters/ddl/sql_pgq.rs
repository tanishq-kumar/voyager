//! PostgreSQL SQL/PGQ and shared relational table/property-graph DDL emitters.

use super::{
    EntityDdlSpec, emit_node_constraint_ddl, emit_node_index_ddl, emit_rel_constraint_ddl,
    emit_rel_index_ddl, is_pure_index_field,
};
use crate::error::{Error, Result};
use crate::ident::{self, IdentKind};
use crate::schema::{
    DdlDialect, FieldDescriptor, FieldType, IndexType, NodeSchema, RelationshipSchema,
    VectorSimilarity, canonical_fulltext_index_name, canonical_vector_index_name,
};

#[cfg(feature = "migrations")]
pub(crate) fn pgq_entity_table_name(
    entity: crate::schema_ir::EntityKind,
    label_or_type: &str,
) -> String {
    match entity {
        crate::schema_ir::EntityKind::Node => pgq_vertex_table_name(label_or_type),
        crate::schema_ir::EntityKind::Relationship => pgq_edge_table_name(label_or_type),
    }
}

#[cfg(feature = "migrations")]
pub(crate) fn emit_drop_table_ddl(
    entity: crate::schema_ir::EntityKind,
    label_or_type: &str,
    is_duckdb: bool,
) -> Result<String> {
    let table = pgq_entity_table_name(entity, label_or_type);
    let q_table = quote_rel_ident(&table, is_duckdb)?;
    Ok(format!("DROP TABLE IF EXISTS {q_table} CASCADE;"))
}

#[cfg(feature = "migrations")]
pub(crate) fn emit_add_column_ddl(
    entity: crate::schema_ir::EntityKind,
    label_or_type: &str,
    field: &FieldDescriptor,
    ddl_dialect: DdlDialect,
) -> Result<String> {
    let is_duckdb = matches!(ddl_dialect, DdlDialect::DuckDb);
    let table = pgq_entity_table_name(entity, label_or_type);
    let q_table = quote_rel_ident(&table, is_duckdb)?;
    let q_col = quote_rel_ident(&field.name, is_duckdb)?;
    let sql_type = field_type_to_sql_field(field, ddl_dialect, &field.name)?;
    let nullability = if !field.nullable { " NOT NULL" } else { "" };
    Ok(format!(
        "ALTER TABLE {q_table} ADD COLUMN IF NOT EXISTS {q_col} {sql_type}{nullability};"
    ))
}

#[cfg(feature = "migrations")]
pub(crate) fn emit_drop_column_ddl(
    entity: crate::schema_ir::EntityKind,
    label_or_type: &str,
    property: &str,
    is_duckdb: bool,
) -> Result<String> {
    let table = pgq_entity_table_name(entity, label_or_type);
    let q_table = quote_rel_ident(&table, is_duckdb)?;
    let q_col = quote_rel_ident(property, is_duckdb)?;
    Ok(format!(
        "ALTER TABLE {q_table} DROP COLUMN IF EXISTS {q_col};"
    ))
}

#[cfg(feature = "migrations")]
pub(crate) fn emit_sql_multi_btree_index_ddl(
    entity: crate::schema_ir::EntityKind,
    owner: &str,
    properties: &[String],
    name: Option<&str>,
    is_duckdb: bool,
    is_drop: bool,
) -> Result<Vec<String>> {
    let table = pgq_entity_table_name(entity, owner);
    let i_name = name
        .map(str::to_string)
        .unwrap_or_else(|| format!("idx_{table}_{}", properties.join("_")));
    let q_idx = if is_duckdb {
        ident::duckdb::quote_object_ident_if_needed(IdentKind::Index, &i_name)?
    } else {
        ident::sql_pgq::quote_object_ident_if_needed(IdentKind::Index, &i_name)?
    };
    let q_table = quote_rel_ident(&table, is_duckdb)?;
    let cols = properties
        .iter()
        .map(|p| quote_rel_ident(p, is_duckdb))
        .collect::<Result<Vec<_>>>()?
        .join(", ");
    if is_drop {
        Ok(vec![format!("DROP INDEX IF EXISTS {q_idx};")])
    } else {
        Ok(vec![format!(
            "CREATE INDEX IF NOT EXISTS {q_idx} ON {q_table} ({cols});"
        )])
    }
}

#[cfg(feature = "migrations")]
pub(crate) fn emit_sql_single_constraint_ddl(
    req: &super::SingleConstraintDdlRequest<'_>,
    unsupported: &mut Vec<String>,
) -> Result<Vec<String>> {
    use crate::schema_ir::ConstraintKind;

    let table = pgq_entity_table_name(req.entity, req.label_or_type);
    let q_table = ident::sql_pgq::quote_ident(&table)?;
    let cols_joined = req
        .properties
        .iter()
        .map(|p| ident::sql_pgq::quote_ident(p))
        .collect::<Result<Vec<_>>>()?
        .join(", ");
    let props_slug = req.properties.join("_");
    let mut stmts = Vec::new();
    match req.kind {
        ConstraintKind::Unique => {
            let c_name = req
                .name
                .map(str::to_string)
                .unwrap_or_else(|| format!("uq_{table}_{props_slug}"));
            if req.is_drop {
                stmts.push(emit_sql_drop_constraint_stmt(&q_table, &c_name)?);
            } else {
                let columns: Vec<&str> = req.properties.iter().map(String::as_str).collect();
                stmts.push(pgq_add_unique_constraint_ddl(&table, &c_name, &columns)?);
            }
        }
        ConstraintKind::Exists => {
            for prop in req.properties {
                let q_col = ident::sql_pgq::quote_ident(prop)?;
                if req.is_drop {
                    stmts.push(format!(
                        "ALTER TABLE {q_table} ALTER COLUMN {q_col} DROP NOT NULL;"
                    ));
                } else {
                    stmts.push(format!(
                        "ALTER TABLE {q_table} ALTER COLUMN {q_col} SET NOT NULL;"
                    ));
                }
            }
        }
        ConstraintKind::Key => {
            let c_name = req
                .name
                .map(str::to_string)
                .unwrap_or_else(|| format!("{table}_pkey"));
            if req.is_drop {
                stmts.push(emit_sql_drop_constraint_stmt(&q_table, &c_name)?);
            } else {
                let q_c =
                    ident::sql_pgq::quote_object_ident_if_needed(IdentKind::Constraint, &c_name)?;
                stmts.push(format!(
                    "ALTER TABLE {q_table} ADD CONSTRAINT {q_c} PRIMARY KEY ({cols_joined});"
                ));
            }
        }
        ConstraintKind::Type => {
            if req.is_drop {
                unsupported.push(format!(
                    "PostgreSQL cannot drop a column TYPE constraint on '{}({})' without specifying a target column type",
                    req.label_or_type,
                    req.properties.join(", ")
                ));
            } else {
                let sql_type = req
                    .property_type
                    .map(|pt| field_type_to_pgq(&FieldType::parse_str(pt)))
                    .unwrap_or("TEXT");
                for prop in req.properties {
                    let q_col = ident::sql_pgq::quote_ident(prop)?;
                    stmts.push(format!(
                        "ALTER TABLE {q_table} ALTER COLUMN {q_col} TYPE {sql_type};"
                    ));
                }
            }
        }
    }
    Ok(stmts)
}

fn quote_rel_ident(value: &str, is_duckdb: bool) -> Result<String> {
    if is_duckdb {
        ident::duckdb::quote_ident(value)
    } else {
        ident::sql_pgq::quote_ident(value)
    }
}

fn validate_pgq_graph_name(graph_name: &str, is_duckdb: bool) -> Result<()> {
    if is_duckdb {
        ident::duckdb::validate_graph_name(graph_name)
    } else {
        ident::sql_pgq::validate_graph_name(graph_name)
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

/// Emits a guarded PostgreSQL `ADD CONSTRAINT ... UNIQUE` statement.
///
/// PostgreSQL has no `ADD CONSTRAINT IF NOT EXISTS`, so a second schema
/// application would otherwise fail before later indexes run. The `DO` block
/// checks `pg_constraint` first and leaves an existing constraint untouched.
pub(crate) fn pgq_add_unique_constraint_ddl(
    table: &str,
    constraint: &str,
    columns: &[&str],
) -> Result<String> {
    let q_table = ident::sql_pgq::quote_ident(table)?;
    let q_constraint =
        ident::sql_pgq::quote_object_ident_if_needed(IdentKind::Constraint, constraint)?;
    let cols = columns
        .iter()
        .map(|column| ident::sql_pgq::quote_ident(column))
        .collect::<Result<Vec<_>>>()?
        .join(", ");
    let table_literal = ident::sql_pgq::quote_string_literal(&q_table)?;
    let constraint_literal = ident::sql_pgq::quote_string_literal(constraint)?;
    let body = format!(
        "\nBEGIN\n  IF NOT EXISTS (\n    SELECT 1 FROM pg_constraint\n    WHERE conname = {constraint_literal}\n      AND conrelid = {table_literal}::regclass\n  ) THEN\n    ALTER TABLE {q_table} ADD CONSTRAINT {q_constraint} UNIQUE ({cols});\n  END IF;\nEND\n"
    );
    let quoted_block = ident::sql_pgq::dollar_quote(&body, "voyager");
    Ok(format!("DO {quoted_block};"))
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
pub fn pgq_vertex_table_name(label: &str) -> String {
    label.to_ascii_lowercase()
}

/// Returns the SQL:2023 PGQ edge table name for a relationship type.
pub fn pgq_edge_table_name(type_name: &str) -> String {
    type_name.to_ascii_lowercase()
}

/// Returns the source endpoint foreign-key column name for an edge table.
pub(crate) fn pgq_edge_source_key(primary_key: &str) -> String {
    format!("src_{primary_key}")
}

/// Returns the destination endpoint foreign-key column name for an edge table.
pub(crate) fn pgq_edge_destination_key(primary_key: &str) -> String {
    format!("dst_{primary_key}")
}

/// Returns the sequence name for a DuckDB edge table surrogate key.
pub fn pgq_edge_sequence_name(type_name: &str, surrogate_col: &str) -> String {
    format!("seq_{}_{}", pgq_edge_table_name(type_name), surrogate_col)
}

/// Resolves a non-clashing surrogate key column name for an edge table.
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
    let is_duckdb = matches!(ddl_dialect, DdlDialect::DuckDb);
    let table = pgq_vertex_table_name(node.primary_label());
    let q_table = quote_rel_ident(&table, is_duckdb)?;

    let mut columns = Vec::new();

    for field in node.fields.values() {
        let q_col = quote_rel_ident(&field.name, is_duckdb)?;
        let sql_type = field_type_to_sql_field(field, ddl_dialect, &field.name)?;
        let nullability = if field.primary_key || !field.nullable {
            " NOT NULL"
        } else {
            ""
        };
        columns.push(format!("{q_col} {sql_type}{nullability}"));
    }

    if let Some(ref pk) = node.primary_key {
        columns.push(format!("PRIMARY KEY ({})", quote_rel_ident(pk, is_duckdb)?));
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
    let is_duckdb = matches!(ddl_dialect, DdlDialect::DuckDb);
    let table = pgq_edge_table_name(&rel.type_name);
    let q_table = quote_rel_ident(&table, is_duckdb)?;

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

    let q_src_key = quote_rel_ident(&src_key, is_duckdb)?;
    let q_tgt_key = quote_rel_ident(&tgt_key, is_duckdb)?;
    let q_src_table = quote_rel_ident(&src_table, is_duckdb)?;
    let q_tgt_table = quote_rel_ident(&tgt_table, is_duckdb)?;
    let q_src_ref_col = quote_rel_ident(src_ref_col, is_duckdb)?;
    let q_tgt_ref_col = quote_rel_ident(tgt_ref_col, is_duckdb)?;

    let mut columns = Vec::new();

    let explicit_pk = rel.derived_primary_key()?;
    if explicit_pk.is_none() {
        let surrogate_name = resolve_edge_surrogate_key_name(rel, &src_key, &tgt_key);
        let q_surrogate = quote_rel_ident(&surrogate_name, is_duckdb)?;
        let surrogate_col_def = match ddl_dialect {
            DdlDialect::DuckDb => {
                let seq_name = pgq_edge_sequence_name(&rel.type_name, &surrogate_name);
                let q_seq =
                    ident::duckdb::quote_object_ident_if_needed(IdentKind::Sequence, &seq_name)?;
                let seq_lit = ident::duckdb::quote_string_literal(&q_seq)?;
                format!("{q_surrogate} BIGINT DEFAULT nextval({seq_lit}) PRIMARY KEY")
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
        let q_col = quote_rel_ident(&field.name, is_duckdb)?;
        let sql_type = field_type_to_sql_field(field, ddl_dialect, &field.name)?;
        let nullability = if field.primary_key || !field.nullable {
            " NOT NULL"
        } else {
            ""
        };
        columns.push(format!("{q_col} {sql_type}{nullability}"));
    }

    if let Some(ref pk_name) = explicit_pk {
        columns.push(format!(
            "PRIMARY KEY ({})",
            quote_rel_ident(pk_name, is_duckdb)?
        ));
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
                let q_seq =
                    ident::duckdb::quote_object_ident_if_needed(IdentKind::Sequence, &seq_name)?;
                statements.push(format!("CREATE SEQUENCE IF NOT EXISTS {q_seq};"));
            }
        }
        statements.push(emit_rel_table_ddl(rel, nodes, dialect)?);
    }
    Ok(statements)
}

/// Emits a SQL:2023 PGQ / DuckPGQ `CREATE PROPERTY GRAPH` DDL statement.
pub fn emit_pgq_property_graph_ddl(
    graph_name: &str,
    nodes: &[&NodeSchema],
    relationships: &[&RelationshipSchema],
) -> Result<String> {
    emit_pgq_property_graph_ddl_with_dialect(graph_name, nodes, relationships, "postgres")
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
    validate_pgq_graph_name(graph_name, is_duckdb)?;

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
        .map(|node| try_pgq_vertex_table_clause(node, is_duckdb))
        .collect::<Result<Vec<_>>>()?;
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

pub(crate) fn try_pgq_vertex_table_clause(node: &NodeSchema, is_duckdb: bool) -> Result<String> {
    let primary_label = node.primary_label();
    let table_name = pgq_vertex_table_name(primary_label);
    let q_table = quote_rel_ident(&table_name, is_duckdb)?;
    let labels_clause = {
        let labels: Vec<&str> = if node.labels.is_empty() {
            vec![primary_label]
        } else {
            node.labels.iter().map(String::as_str).collect()
        };
        labels
            .iter()
            .map(|label| Ok(format!("LABEL {}", quote_rel_ident(label, is_duckdb)?)))
            .collect::<Result<Vec<_>>>()?
            .join(" ")
    };

    if is_duckdb {
        // DuckPGQ automatically exposes all columns and rejects KEY and PROPERTIES clauses.
        return Ok(format!("    {q_table} {labels_clause}"));
    }

    let props_clause = if node.fields.is_empty() {
        String::new()
    } else {
        let field_names: Vec<String> = node
            .fields
            .keys()
            .map(|k| quote_rel_ident(k, is_duckdb))
            .collect::<Result<Vec<_>>>()?;
        format!(" PROPERTIES ({})", field_names.join(", "))
    };

    if let Some(ref pk) = node.primary_key {
        Ok(format!(
            "    {q_table} KEY ({}) {labels_clause}{props_clause}",
            quote_rel_ident(pk, is_duckdb)?
        ))
    } else {
        Ok(format!("    {q_table} {labels_clause}{props_clause}"))
    }
}

fn emit_sql_drop_constraint_stmt(q_table: &str, constraint: &str) -> Result<String> {
    let q_constraint =
        ident::sql_pgq::quote_object_ident_if_needed(IdentKind::Constraint, constraint)?;
    Ok(format!(
        "ALTER TABLE {q_table} DROP CONSTRAINT IF EXISTS {q_constraint};"
    ))
}

pub(crate) fn pgq_edge_table_clause(
    rel: &RelationshipSchema,
    nodes: &[&NodeSchema],
    is_duckdb: bool,
) -> Result<String> {
    let table_name = pgq_edge_table_name(&rel.type_name);
    let q_table = quote_rel_ident(&table_name, is_duckdb)?;
    let q_label = quote_rel_ident(&rel.type_name, is_duckdb)?;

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

    let q_src_key = quote_rel_ident(&src_key, is_duckdb)?;
    let q_src_table = quote_rel_ident(&src_table, is_duckdb)?;
    let q_src_ref = quote_rel_ident(src_ref_col, is_duckdb)?;
    let q_tgt_key = quote_rel_ident(&tgt_key, is_duckdb)?;
    let q_tgt_table = quote_rel_ident(&tgt_table, is_duckdb)?;
    let q_tgt_ref = quote_rel_ident(tgt_ref_col, is_duckdb)?;

    if is_duckdb {
        // DuckPGQ rejects PROPERTIES clauses on EDGE TABLES.
        Ok(format!(
            "    {q_table}\n      SOURCE KEY ({q_src_key}) REFERENCES {q_src_table} ({q_src_ref})\n      DESTINATION KEY ({q_tgt_key}) REFERENCES {q_tgt_table} ({q_tgt_ref})\n      LABEL {q_label}"
        ))
    } else {
        let props_clause = if rel.fields.is_empty() {
            String::new()
        } else {
            let field_names: Vec<String> = rel
                .fields
                .keys()
                .map(|k| quote_rel_ident(k, is_duckdb))
                .collect::<Result<Vec<_>>>()?;
            format!(" PROPERTIES ({})", field_names.join(", "))
        };

        Ok(format!(
            "    {q_table}\n      SOURCE KEY ({q_src_key}) REFERENCES {q_src_table} ({q_src_ref})\n      DESTINATION KEY ({q_tgt_key}) REFERENCES {q_tgt_table} ({q_tgt_ref})\n      LABEL {q_label}{props_clause}"
        ))
    }
}

/// Emits `ALTER PROPERTY GRAPH ... ADD VERTEX TABLES` for nodes added to an existing graph.
pub fn emit_pgq_alter_add_vertex_tables_ddl(
    graph_name: &str,
    nodes: &[&NodeSchema],
    dialect: &str,
) -> Result<String> {
    let ddl_dialect = parse_table_ddl_dialect(dialect)?;
    let is_duckdb = matches!(ddl_dialect, DdlDialect::DuckDb);
    validate_pgq_graph_name(graph_name, is_duckdb)?;
    if nodes.is_empty() {
        return Ok(String::new());
    }
    let clauses: Vec<String> = nodes
        .iter()
        .map(|node| try_pgq_vertex_table_clause(node, is_duckdb))
        .collect::<Result<Vec<_>>>()?;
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
    let ddl_dialect = parse_table_ddl_dialect(dialect)?;
    let is_duckdb = matches!(ddl_dialect, DdlDialect::DuckDb);
    validate_pgq_graph_name(graph_name, is_duckdb)?;
    if relationships.is_empty() {
        return Ok(String::new());
    }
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
pub fn emit_pgq_alter_drop_vertex_tables_ddl(
    graph_name: &str,
    tables: &[String],
) -> Result<String> {
    ident::sql_pgq::validate_graph_name(graph_name)?;
    if tables.is_empty() {
        return Ok(String::new());
    }
    let names: Vec<String> = tables
        .iter()
        .map(|t| ident::sql_pgq::quote_ident(t))
        .collect::<Result<Vec<_>>>()?;
    Ok(format!(
        "ALTER PROPERTY GRAPH {graph_name}\n  DROP VERTEX TABLES ({});",
        names.join(", ")
    ))
}

/// Emits `ALTER PROPERTY GRAPH ... DROP EDGE TABLES` for edge tables removed from a graph.
pub fn emit_pgq_alter_drop_edge_tables_ddl(graph_name: &str, tables: &[String]) -> Result<String> {
    ident::sql_pgq::validate_graph_name(graph_name)?;
    if tables.is_empty() {
        return Ok(String::new());
    }
    let names: Vec<String> = tables
        .iter()
        .map(|t| ident::sql_pgq::quote_ident(t))
        .collect::<Result<Vec<_>>>()?;
    Ok(format!(
        "ALTER PROPERTY GRAPH {graph_name}\n  DROP EDGE TABLES ({});",
        names.join(", ")
    ))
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
pub fn emit_pgq_drop_property_graph_ddl(graph_name: &str) -> Result<String> {
    ident::sql_pgq::validate_graph_name(graph_name)?;
    Ok(format!("DROP PROPERTY GRAPH IF EXISTS {graph_name};"))
}

/// Emits a SQL:2023 PGQ / DuckPGQ `DROP PROPERTY GRAPH` DDL statement with explicit dialect targeting.
pub fn emit_pgq_drop_property_graph_ddl_with_dialect(
    graph_name: &str,
    dialect: &str,
) -> Result<String> {
    let ddl_dialect = parse_table_ddl_dialect(dialect)?;
    if matches!(ddl_dialect, DdlDialect::DuckDb) {
        ident::duckdb::validate_graph_name(graph_name)?;
        Ok(format!("DROP PROPERTY GRAPH IF EXISTS {graph_name};"))
    } else {
        emit_pgq_drop_property_graph_ddl(graph_name)
    }
}

pub(crate) fn emit_sql_entity_index_ddl(
    spec: &EntityDdlSpec<'_>,
    is_drop: bool,
) -> Result<Vec<String>> {
    let table = spec.sql_table_name();
    let q_table = ident::sql_pgq::quote_ident(&table)?;
    let mut statements = Vec::new();

    for field in spec.fields.values() {
        if !is_pure_index_field(field) {
            continue;
        }
        let q_col = ident::sql_pgq::quote_ident(&field.name)?;
        let custom_name = field
            .vector_config
            .as_ref()
            .and_then(|vc| vc.index_name.clone());
        let idx_name = custom_name.unwrap_or_else(|| {
            if field.index_type == Some(IndexType::Vector) {
                canonical_vector_index_name(spec.label_or_type, &field.name, DdlDialect::Sql)
            } else {
                format!("idx_{table}_{}", field.name)
            }
        });
        let q_idx = ident::sql_pgq::quote_object_ident_if_needed(IdentKind::Index, &idx_name)?;
        if is_drop {
            statements.push(format!("DROP INDEX IF EXISTS {q_idx};"));
        } else if field.index_type == Some(IndexType::Vector) {
            let opclass = if let Some(ref vc) = field.vector_config {
                vc.similarity.metric_for(DdlDialect::Sql)
            } else {
                VectorSimilarity::Cosine.metric_for(DdlDialect::Sql)
            };
            statements.push(format!(
                "CREATE INDEX IF NOT EXISTS {q_idx} ON {q_table} USING hnsw ({q_col} {opclass});"
            ));
        } else {
            statements.push(format!(
                "CREATE INDEX IF NOT EXISTS {q_idx} ON {q_table} ({q_col});"
            ));
        }
    }

    for ft in spec.fulltext_indexes {
        let idx_name = if ft.name.is_empty() {
            canonical_fulltext_index_name(spec.label_or_type, &ft.properties, DdlDialect::Sql)
        } else {
            ft.name.clone()
        };
        let q_idx = ident::sql_pgq::quote_object_ident_if_needed(IdentKind::Index, &idx_name)?;
        if is_drop {
            statements.push(format!("DROP INDEX IF EXISTS {q_idx};"));
        } else {
            let analyzer = match ft.analyzer.as_deref() {
                Some("standard") | None | Some("") => "english",
                Some(other) => other,
            };
            ident::sql_pgq::validate_pg_regconfig(analyzer)?;
            let analyzer_lit = ident::sql_pgq::quote_string_literal(analyzer)?;
            let expr = ft
                .properties
                .iter()
                .map(|p| ident::sql_pgq::quote_ident(p))
                .collect::<Result<Vec<_>>>()?
                .join(" || ' ' || ");
            statements.push(format!(
                "CREATE INDEX IF NOT EXISTS {q_idx} ON {q_table} USING gin (to_tsvector({analyzer_lit}, {expr}));"
            ));
        }
    }

    Ok(statements)
}

pub(crate) fn emit_sql_entity_constraint_ddl(
    spec: &EntityDdlSpec<'_>,
    is_drop: bool,
) -> Result<Vec<String>> {
    let table = spec.sql_table_name();
    let q_table = ident::sql_pgq::quote_ident(&table)?;
    let mut statements = Vec::new();

    for field in spec.fields.values() {
        if field.unique && !field.primary_key {
            let constraint = format!("uq_{table}_{}", field.name);
            if is_drop {
                statements.push(emit_sql_drop_constraint_stmt(&q_table, &constraint)?);
            } else {
                statements.push(pgq_add_unique_constraint_ddl(
                    &table,
                    &constraint,
                    &[field.name.as_str()],
                )?);
            }
        }
    }

    Ok(statements)
}
