//! Multi-Dialect DDL Migration Emitters for Voyager OGM.
//!
//! Generates deterministic, standard-compliant schema migration statements
//! across openCypher (Neo4j / Memgraph), FalkorDB, Apache AGE, ISO GQL, and
//! SQL:2023 PGQ / DuckPGQ directly from `SchemaRegistry` metadata.

mod age;
mod cypher;
mod duckdb;
mod falkordb;
mod gql;
mod memgraph;
mod sql_pgq;

use std::collections::BTreeMap;

use crate::error::{Error, Result};
pub use crate::schema::DdlDialect;
use crate::schema::{FieldDescriptor, FullTextIndexConfig, NodeSchema, RelationshipSchema};

pub use cypher::{
    cypher_constraint_name, cypher_index_name, cypher_rel_constraint_name, cypher_rel_index_name,
    emit_cypher_drop_node_ddl, emit_cypher_drop_rel_ddl, emit_cypher_node_ddl, emit_cypher_rel_ddl,
    emit_cypher25_drop_graph_type_ddl, emit_cypher25_graph_type_ddl, field_type_to_neo4j,
};
pub use duckdb::validate_duckpgq_graph_name;
pub use falkordb::DEFAULT_FALKORDB_GRAPH;
pub use gql::{
    emit_gql_alter_node_ddl, emit_gql_alter_rel_ddl, emit_gql_drop_graph_type_ddl,
    emit_gql_graph_type_ddl, field_type_to_gql,
};
pub use memgraph::{
    emit_memgraph_drop_node_ddl, emit_memgraph_drop_rel_ddl, emit_memgraph_node_ddl,
    emit_memgraph_rel_ddl,
};
#[cfg(all(feature = "migrations", test))]
pub(crate) use sql_pgq::pgq_add_unique_constraint_ddl;
#[cfg(feature = "migrations")]
pub(crate) use sql_pgq::{
    emit_add_column_ddl, emit_drop_column_ddl, emit_drop_table_ddl, try_pgq_vertex_table_clause,
};
pub use sql_pgq::{
    emit_node_table_ddl, emit_pgq_alter_add_edge_tables_ddl, emit_pgq_alter_add_vertex_tables_ddl,
    emit_pgq_alter_drop_edge_tables_ddl, emit_pgq_alter_drop_vertex_tables_ddl,
    emit_pgq_drop_property_graph_ddl, emit_pgq_drop_property_graph_ddl_with_dialect,
    emit_pgq_property_graph_ddl, emit_pgq_property_graph_ddl_with_dialect, emit_pgq_schema_ddl,
    emit_rel_table_ddl, emit_table_ddl, field_type_to_pgq, field_type_to_sql,
    field_type_to_sql_field, parse_table_ddl_dialect, pgq_edge_sequence_name, pgq_edge_table_name,
    pgq_vertex_table_name, resolve_edge_surrogate_key_name,
};
#[cfg(feature = "migrations")]
pub(crate) use sql_pgq::{
    emit_pgq_alter_add_edge_clauses_ddl, emit_pgq_alter_add_vertex_clauses_ddl,
    emit_pgq_property_graph_ddl_from_clauses, pgq_edge_table_clause,
};
pub(crate) use sql_pgq::{pgq_edge_destination_key, pgq_edge_source_key};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EntityDdlKind {
    Node,
    Relationship,
}

pub(crate) struct EntityDdlSpec<'a> {
    pub kind: EntityDdlKind,
    pub label_or_type: &'a str,
    pub fields: &'a BTreeMap<String, FieldDescriptor>,
    pub fulltext_indexes: &'a [FullTextIndexConfig],
    pub primary_key: Option<&'a str>,
    pub rel_for_duckdb_pk: Option<&'a RelationshipSchema>,
}

impl<'a> EntityDdlSpec<'a> {
    pub(crate) fn from_node(node: &'a NodeSchema) -> Self {
        Self {
            kind: EntityDdlKind::Node,
            label_or_type: node.primary_label(),
            fields: &node.fields,
            fulltext_indexes: &node.fulltext_indexes,
            primary_key: node.primary_key.as_deref(),
            rel_for_duckdb_pk: None,
        }
    }

    pub(crate) fn from_rel(rel: &'a RelationshipSchema) -> Self {
        Self {
            kind: EntityDdlKind::Relationship,
            label_or_type: &rel.type_name,
            fields: &rel.fields,
            fulltext_indexes: &rel.fulltext_indexes,
            primary_key: None,
            rel_for_duckdb_pk: Some(rel),
        }
    }

    pub(crate) fn is_node(&self) -> bool {
        self.kind == EntityDdlKind::Node
    }

    pub(crate) fn sql_table_name(&self) -> String {
        match self.kind {
            EntityDdlKind::Node => pgq_vertex_table_name(self.label_or_type),
            EntityDdlKind::Relationship => pgq_edge_table_name(self.label_or_type),
        }
    }

    pub(crate) fn cypher_constraint_name(&self, prop: &str, kind: &str) -> String {
        match self.kind {
            EntityDdlKind::Node => cypher_constraint_name(self.label_or_type, prop, kind),
            EntityDdlKind::Relationship => {
                cypher_rel_constraint_name(self.label_or_type, prop, kind)
            }
        }
    }

    pub(crate) fn cypher_index_name(&self, prop: &str) -> String {
        match self.kind {
            EntityDdlKind::Node => cypher_index_name(self.label_or_type, prop),
            EntityDdlKind::Relationship => cypher_rel_index_name(self.label_or_type, prop),
        }
    }

    pub(crate) fn cypher_var(&self) -> &'static str {
        match self.kind {
            EntityDdlKind::Node => "n",
            EntityDdlKind::Relationship => "r",
        }
    }

    pub(crate) fn cypher_pattern(&self, quoted_label: &str) -> String {
        match self.kind {
            EntityDdlKind::Node => format!("(n:{quoted_label})"),
            EntityDdlKind::Relationship => format!("()-[r:{quoted_label}]-()"),
        }
    }

    pub(crate) fn duckdb_fts_pk(&self) -> Result<String> {
        match self.rel_for_duckdb_pk {
            Some(rel) => Ok(rel.derived_primary_key()?.unwrap_or_else(|| {
                let src_key = pgq_edge_source_key("id");
                let dst_key = pgq_edge_destination_key("id");
                resolve_edge_surrogate_key_name(rel, &src_key, &dst_key)
            })),
            None => Ok(self.primary_key.unwrap_or("id").to_string()),
        }
    }
}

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

fn unknown_ddl_dialect_error(dialect: &str) -> Error {
    Error::UnsupportedDialect {
        dialect: format!("'{dialect}'"),
        feature: "DDL generation. Supported DDL dialects: cypher/opencypher/neo4j, memgraph, sql/postgres/postgresql/sql_pgq/pgq, falkordb/falkor, age/apache_age/postgres_age, and duckdb/duckpgq/duck_pgq".to_string(),
    }
}

fn age_constraint_unsupported_error(op: DdlOp) -> Error {
    Error::UnsupportedDialect {
        dialect: "Apache AGE".to_string(),
        feature: format!(
            "Cypher '{}' queries. Indexes and constraints in Apache AGE must be defined directly on the underlying PostgreSQL relational tables (e.g. CREATE INDEX ON \"<graph>\".\"<Label>\" USING gin (properties)).",
            op.name()
        ),
    }
}

/// Checks dialect compatibility for a given DDL operation, returning the dialect family.
///
/// The alias table lives in [`DdlDialect::parse_str`] and is shared with query
/// compilation and table DDL, so every spelling the query side accepts reaches
/// the same DDL family here. Unknown dialects are rejected instead of silently
/// falling back to openCypher DDL.
pub(crate) fn ensure_ddl_supported(dialect: &str, op: DdlOp) -> Result<DdlDialect> {
    let Some(family) = DdlDialect::parse_str(dialect) else {
        return Err(unknown_ddl_dialect_error(dialect));
    };
    match family {
        DdlDialect::Age if matches!(op, DdlOp::CreateConstraint | DdlOp::DropConstraint) => {
            Err(age_constraint_unsupported_error(op))
        }
        other => Ok(other),
    }
}

/// Predicate identifying whether a field requires a pure index (excluding unique/primary_key).
#[inline]
pub(crate) fn is_pure_index_field(field: &FieldDescriptor) -> bool {
    field.indexed && !field.unique && !field.primary_key
}

fn emit_entity_index_ddl_with_graph(
    spec: &EntityDdlSpec<'_>,
    dialect: &str,
    graph_name: Option<&str>,
    is_drop: bool,
) -> Result<Vec<String>> {
    let op = if is_drop {
        DdlOp::DropIndex
    } else {
        DdlOp::CreateIndex
    };
    match ensure_ddl_supported(dialect, op)? {
        DdlDialect::Memgraph => memgraph::emit_memgraph_entity_index_ddl(spec, is_drop),
        DdlDialect::DuckDb => duckdb::emit_duckdb_entity_index_ddl(spec, is_drop),
        DdlDialect::FalkorDb => falkordb::emit_falkordb_entity_index_ddl(spec, is_drop),
        DdlDialect::Age => age::emit_age_entity_index_ddl(spec, graph_name, is_drop),
        DdlDialect::Sql => sql_pgq::emit_sql_entity_index_ddl(spec, is_drop),
        DdlDialect::Cypher => cypher::emit_cypher_entity_index_ddl(spec, is_drop),
    }
}

fn emit_entity_constraint_ddl_with_graph(
    spec: &EntityDdlSpec<'_>,
    dialect: &str,
    include_type_constraints: bool,
    graph_name: Option<&str>,
    is_drop: bool,
) -> Result<Vec<String>> {
    let op = if is_drop {
        DdlOp::DropConstraint
    } else {
        DdlOp::CreateConstraint
    };
    let Some(family) = DdlDialect::parse_str(dialect) else {
        return Err(unknown_ddl_dialect_error(dialect));
    };
    match family {
        DdlDialect::FalkorDb => {
            falkordb::emit_falkordb_constraint_commands(spec, graph_name, is_drop)
        }
        DdlDialect::Memgraph => memgraph::emit_memgraph_entity_constraint_ddl(spec, is_drop),
        DdlDialect::Sql => sql_pgq::emit_sql_entity_constraint_ddl(spec, is_drop),
        DdlDialect::DuckDb => duckdb::emit_duckdb_entity_constraint_ddl(spec, is_drop),
        DdlDialect::Cypher => {
            cypher::emit_cypher_entity_constraint_ddl(spec, include_type_constraints, is_drop)
        }
        DdlDialect::Age => {
            if !is_drop
                && !spec.fields.values().any(|field| {
                    field.unique
                        || field.primary_key
                        || field.emits_existence_constraint()
                        || include_type_constraints
                })
            {
                // A plain label or relationship type with no constraints is a no-op on Apache AGE.
                return Ok(Vec::new());
            }
            age::validate_age_entity_identifiers(spec, graph_name)?;
            Err(age_constraint_unsupported_error(op))
        }
    }
}

#[cfg(feature = "migrations")]
pub(crate) struct SingleConstraintDdlRequest<'a> {
    pub entity: crate::schema_ir::EntityKind,
    pub label_or_type: &'a str,
    pub properties: &'a [String],
    pub kind: crate::schema_ir::ConstraintKind,
    pub property_type: Option<&'a str>,
    pub name: Option<&'a str>,
    pub is_drop: bool,
}

#[cfg(feature = "migrations")]
pub(crate) struct SingleIndexDdlRequest<'a> {
    pub entity: crate::schema_ir::EntityKind,
    pub labels_or_types: &'a [String],
    pub properties: &'a [String],
    pub index_type: &'a str,
    pub name: Option<&'a str>,
    pub options: Option<&'a serde_json::Value>,
    pub is_drop: bool,
}

#[cfg(feature = "migrations")]
pub(crate) fn emit_single_constraint_ddl(
    req: &SingleConstraintDdlRequest<'_>,
    ddl_dialect: DdlDialect,
    graph_name: Option<&str>,
    unsupported: &mut Vec<String>,
) -> Result<Vec<String>> {
    match ddl_dialect {
        DdlDialect::Cypher => cypher::emit_cypher_single_constraint_ddl(req),
        DdlDialect::Memgraph => memgraph::emit_memgraph_single_constraint_ddl(req, unsupported),
        DdlDialect::FalkorDb => {
            falkordb::emit_falkordb_single_constraint_ddl(req, graph_name, unsupported)
        }
        DdlDialect::Sql => sql_pgq::emit_sql_single_constraint_ddl(req, unsupported),
        DdlDialect::DuckDb => duckdb::emit_duckdb_single_constraint_ddl(req, unsupported),
        DdlDialect::Age => age::emit_age_single_constraint_ddl(req, graph_name, unsupported),
    }
}

#[cfg(feature = "migrations")]
pub(crate) fn emit_single_index_ddl(
    req: &SingleIndexDdlRequest<'_>,
    dialect_str: &str,
    ddl_dialect: DdlDialect,
    graph_name: Option<&str>,
) -> Result<Vec<String>> {
    use crate::schema::{
        FieldType, IndexType, RelationshipSchema, VectorSimilarity, canonical_fulltext_index_name,
    };
    use crate::schema_ir::EntityKind;

    let Some(owner) = req.labels_or_types.first() else {
        return Err(Error::MigrationError(
            "Index step requires at least one label or relationship type".to_string(),
        ));
    };
    let entity_kind = match req.entity {
        EntityKind::Node => EntityDdlKind::Node,
        EntityKind::Relationship => EntityDdlKind::Relationship,
    };
    let rel_for_duckdb = (entity_kind == EntityDdlKind::Relationship
        && ddl_dialect == DdlDialect::DuckDb)
        .then(|| RelationshipSchema::new(owner, owner));

    if req.index_type.eq_ignore_ascii_case("FULLTEXT") {
        let idx_name = req
            .name
            .map(str::to_string)
            .unwrap_or_else(|| canonical_fulltext_index_name(owner, req.properties, ddl_dialect));
        let analyzer = req
            .options
            .and_then(|o| o.get("analyzer"))
            .and_then(serde_json::Value::as_str);
        let mut ft = FullTextIndexConfig::new(idx_name, req.properties.to_vec());
        if let Some(a) = analyzer {
            ft = ft.with_analyzer(a.to_string());
        }
        let fields = BTreeMap::new();
        let fulltext = [ft];
        let spec = EntityDdlSpec {
            kind: entity_kind,
            label_or_type: owner,
            fields: &fields,
            fulltext_indexes: &fulltext,
            primary_key: None,
            rel_for_duckdb_pk: rel_for_duckdb.as_ref(),
        };
        return emit_entity_index_ddl_with_graph(&spec, dialect_str, graph_name, req.is_drop);
    }

    let Some(prop) = req.properties.first() else {
        return Err(Error::MigrationError(
            "Index step requires at least one property".to_string(),
        ));
    };

    if req.properties.len() > 1 && req.index_type.eq_ignore_ascii_case("BTREE") {
        match ddl_dialect {
            DdlDialect::Cypher => {
                return cypher::emit_cypher_multi_btree_index_ddl(
                    req.entity,
                    owner,
                    req.properties,
                    req.name,
                    req.is_drop,
                );
            }
            DdlDialect::Sql | DdlDialect::DuckDb => {
                return sql_pgq::emit_sql_multi_btree_index_ddl(
                    req.entity,
                    owner,
                    req.properties,
                    req.name,
                    matches!(ddl_dialect, DdlDialect::DuckDb),
                    req.is_drop,
                );
            }
            _ => {}
        }
    }

    let parsed_kind = IndexType::parse_str(req.index_type).unwrap_or(IndexType::BTree);
    if parsed_kind != IndexType::Vector
        && ddl_dialect == DdlDialect::Cypher
        && let Some(explicit) = req.name
    {
        return cypher::emit_cypher_named_single_index_ddl(
            req.entity,
            owner,
            prop,
            parsed_kind,
            explicit,
            req.is_drop,
        );
    }

    let mut fd = FieldDescriptor::new(prop, FieldType::Any).with_index_type(parsed_kind);
    if parsed_kind == IndexType::Vector {
        let dims = req
            .options
            .and_then(|o| o.get("dimensions"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(crate::schema::DEFAULT_VECTOR_DIMENSIONS as u64) as usize;
        let sim = req
            .options
            .and_then(|o| o.get("similarity"))
            .and_then(serde_json::Value::as_str)
            .and_then(VectorSimilarity::parse_str)
            .unwrap_or(VectorSimilarity::Cosine);
        fd = fd.with_vector_index(dims, sim, req.name.map(str::to_string));
    }
    let fields = BTreeMap::from([(prop.clone(), fd)]);
    let spec = EntityDdlSpec {
        kind: entity_kind,
        label_or_type: owner,
        fields: &fields,
        fulltext_indexes: &[],
        primary_key: None,
        rel_for_duckdb_pk: rel_for_duckdb.as_ref(),
    };
    emit_entity_index_ddl_with_graph(&spec, dialect_str, graph_name, req.is_drop)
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
    emit_entity_index_ddl_with_graph(&EntityDdlSpec::from_node(node), dialect, graph_name, false)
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
    emit_entity_index_ddl_with_graph(&EntityDdlSpec::from_rel(rel), dialect, graph_name, false)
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
    emit_entity_constraint_ddl_with_graph(
        &EntityDdlSpec::from_node(node),
        dialect,
        include_type_constraints,
        graph_name,
        false,
    )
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
    emit_entity_constraint_ddl_with_graph(
        &EntityDdlSpec::from_rel(rel),
        dialect,
        include_type_constraints,
        graph_name,
        false,
    )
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
    emit_entity_index_ddl_with_graph(&EntityDdlSpec::from_node(node), dialect, graph_name, true)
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
    emit_entity_index_ddl_with_graph(&EntityDdlSpec::from_rel(rel), dialect, graph_name, true)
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
    emit_entity_constraint_ddl_with_graph(
        &EntityDdlSpec::from_node(node),
        dialect,
        include_type_constraints,
        graph_name,
        true,
    )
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
    emit_entity_constraint_ddl_with_graph(
        &EntityDdlSpec::from_rel(rel),
        dialect,
        include_type_constraints,
        graph_name,
        true,
    )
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
