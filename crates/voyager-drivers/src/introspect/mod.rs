//! Live schema introspection.
//!
//! [`introspect`] connects to a database and reads its graph schema (labels,
//! relationship types and their endpoints, properties, constraints and
//! indexes) into a [`SchemaDocument`] (`GraphSchema` is a type alias for
//! compatibility). Serialised to JSON, a [`SchemaDocument`] shares one unified
//! Schema Spec v1 shape with Python `export_schema(models)` and
//! `voyager introspect --format json`.
//!
//! # What a live database cannot report
//!
//! Some keys of a model export describe the Python declaration and have no
//! database counterpart. They are present and `null` in a live schema:
//! `model`, `description` (node, relationship and property), `attribute`,
//! `has_default`, `constraints` (the `Field` value constraints) and the node's
//! `relationship_attributes`. `default`
//! is omitted. `primary_key` is `null` unless the engine has a key constraint
//! (Neo4j Enterprise `NODE_KEY`, a PostgreSQL `PRIMARY KEY`): a uniqueness
//! constraint does not tell a primary key apart from a unique property.
//!
//! # How property facts are derived
//!
//! - `unique`: a single-property uniqueness or key constraint.
//! - `nullable`: `false` only with an existence (`NOT NULL`) or key constraint.
//!   Without such a constraint the engine cannot promise a value, so a
//!   property that happens to be set on every sampled entity stays nullable.
//! - `indexed` / `index_type`: a single-property index that does not back a
//!   constraint. An index created by a uniqueness constraint is listed under
//!   `indexes` with `owning_constraint` set, but does not set `indexed`; this
//!   matches the DDL generated from models, which creates no separate index
//!   for unique or primary-key properties.
//! - `type`: a property type constraint when one exists; otherwise the value
//!   types seen in a bounded sample of at most
//!   [`IntrospectOptions::sample_size`] entities per label or relationship
//!   type. One type gives that type, several give `ANY`, none (a property known
//!   only from a constraint or an index) gives `null`.
//! - Relationship `source_labels` / `target_labels`: the labels of the
//!   endpoints of at most `sample_size` sampled relationships.
//!
//! # Engines
//!
//! - Neo4j 5.13+ and Memgraph: catalogs through `SHOW CONSTRAINTS` /
//!   `SHOW INDEXES` (Neo4j) and `SHOW CONSTRAINT INFO` / `SHOW INDEX INFO`
//!   (Memgraph); property types through `valueType()`.
//! - FalkorDB: `db.labels()`, `db.relationshipTypes()`, `db.indexes()` and
//!   `db.constraints()`; property types through `typeOf()`. Redis exposes the
//!   URI's graph; the opt-in 4.x Bolt listener exposes its single default graph.
//! - PostgreSQL SQL/PGQ (experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build) property graphs: the `pg_propgraph_*` catalogs,
//!   with types, keys, `NOT NULL`, unique constraints and indexes read from the
//!   element tables. Requires the graph name (`?graph=` in the URI).
//! - Apache AGE and DuckDB return an `UNSUPPORTED_FEATURE` error.

#[cfg(any(feature = "bolt", feature = "redis"))]
mod cypher;
pub mod parse;
#[cfg(feature = "postgres")]
mod pgq;
#[cfg(feature = "postgres")]
#[cfg_attr(docsrs, doc(cfg(feature = "postgres")))]
pub use pgq::{
    PGQ_UNSUPPORTED_WARNING_CODE, PgqSupport, no_pgq_support_message, pgq_unavailable_guidance,
    probe_pgq_support,
};

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;

use crate::error::{NetError, Result};
use crate::uri::{DatabaseProtocol, ParsedUri};
use voyager_ogm::FieldType;

pub use voyager_ogm::schema_ir::{
    Confidence, ConstraintEntry, ConstraintKind, EntityKind, IndexEntry, NodeEntry, PgqElementKind,
    PgqElementMapping, PgqPhysicalSchema, PropertyEntry, RelationshipEntry, SCHEMA_SPEC_VERSION,
    SchemaDocument, SchemaSource, SourceKind, VectorInfo,
};

/// Backwards-compatible alias for [`SchemaDocument`].
pub type GraphSchema = SchemaDocument;

/// Default number of entities sampled per label or relationship type.
pub const DEFAULT_SAMPLE_SIZE: usize = 1000;

/// Options for [`introspect`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IntrospectOptions {
    /// Maximum number of nodes sampled per label (and relationships per type)
    /// to derive property value types and relationship endpoints.
    pub sample_size: usize,
}

impl IntrospectOptions {
    /// Creates default introspection options (`sample_size = DEFAULT_SAMPLE_SIZE`).
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the maximum number of entities sampled per label or relationship type.
    pub fn with_sample_size(mut self, sample_size: usize) -> Self {
        self.sample_size = sample_size;
        self
    }
}

impl Default for IntrospectOptions {
    fn default() -> Self {
        Self {
            sample_size: DEFAULT_SAMPLE_SIZE,
        }
    }
}

/// Where a [`SchemaDocument`] was read from.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[non_exhaustive]
pub struct SourceInfo {
    /// `neo4j`, `memgraph`, `falkordb` or `postgresql`.
    pub engine: String,
    /// Server version, when reported.
    pub server_version: Option<String>,
    /// Server edition (Neo4j `community` / `enterprise`), when reported.
    pub edition: Option<String>,
    /// Database (Neo4j), graph key (FalkorDB) or property graph (PostgreSQL).
    pub database: Option<String>,
    /// The sample size used for property types and relationship endpoints.
    pub sample_size: usize,
}

impl SourceInfo {
    /// Creates source metadata for `engine` with the configured `sample_size`.
    pub fn new(engine: impl Into<String>, sample_size: usize) -> Self {
        Self {
            engine: engine.into(),
            server_version: None,
            edition: None,
            database: None,
            sample_size,
        }
    }

    /// Sets the reported server version.
    pub fn with_server_version(mut self, server_version: Option<String>) -> Self {
        self.server_version = server_version;
        self
    }

    /// Sets the reported server edition.
    pub fn with_edition(mut self, edition: Option<String>) -> Self {
        self.edition = edition;
        self
    }

    /// Sets the database, graph key, or property graph name.
    pub fn with_database(mut self, database: Option<String>) -> Self {
        self.database = database;
        self
    }
}

impl From<SourceInfo> for SchemaSource {
    fn from(info: SourceInfo) -> Self {
        Self::observed(info.engine)
            .with_server_version(info.server_version)
            .with_edition(info.edition)
            .with_database(info.database)
            .with_sample_size(Some(info.sample_size))
    }
}

/// Collects catalog facts and assembles a [`SchemaDocument`].
#[derive(Debug, Default)]
pub struct SchemaBuilder {
    labels: BTreeSet<String>,
    rel_types: BTreeSet<String>,
    node_types: BTreeMap<String, BTreeMap<String, BTreeSet<String>>>,
    rel_types_props: BTreeMap<String, BTreeMap<String, BTreeSet<String>>>,
    sampled_field_types: BTreeMap<(EntityKind, String, String), BTreeSet<FieldType>>,
    endpoints: BTreeMap<String, (BTreeSet<String>, BTreeSet<String>)>,
    constraints: Vec<ConstraintEntry>,
    indexes: Vec<IndexEntry>,
    declared_types: BTreeMap<(EntityKind, String, String), String>,
    declared_field_types: BTreeMap<(EntityKind, String, String), FieldType>,
    physical: Option<PgqPhysicalSchema>,
}

impl SchemaBuilder {
    /// Creates an empty builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Records a node label.
    pub fn add_label(&mut self, label: impl Into<String>) {
        let label = label.into();
        if !label.is_empty() && !voyager_ogm::migrations::is_internal_migration_entity(&label) {
            self.labels.insert(label);
        }
    }

    /// Records a relationship type.
    pub fn add_relationship_type(&mut self, rel_type: impl Into<String>) {
        let rel_type = rel_type.into();
        if !rel_type.is_empty() && !voyager_ogm::migrations::is_internal_migration_entity(&rel_type)
        {
            self.rel_types.insert(rel_type);
        }
    }

    /// Records a value type seen for a property (`type_name` is normalised).
    pub fn add_property_type(
        &mut self,
        entity: EntityKind,
        owner: &str,
        property: &str,
        type_name: Option<&str>,
    ) {
        let map = match entity {
            EntityKind::Node => {
                self.add_label(owner);
                &mut self.node_types
            }
            EntityKind::Relationship => {
                self.add_relationship_type(owner);
                &mut self.rel_types_props
            }
        };
        let types = map
            .entry(owner.to_string())
            .or_default()
            .entry(property.to_string())
            .or_default();
        if let Some(raw) = type_name {
            if let Some(normalised) = parse::normalize_value_type(raw) {
                types.insert(normalised);
            }
            if let Some(ft) = parse::parse_value_field_type(raw) {
                self.sampled_field_types
                    .entry((entity, owner.to_string(), property.to_string()))
                    .or_default()
                    .insert(ft);
            }
        }
    }

    /// Records one sampled source and target label of a relationship type.
    pub fn add_endpoint(&mut self, rel_type: &str, source: Option<&str>, target: Option<&str>) {
        self.add_relationship_type(rel_type);
        let entry = self.endpoints.entry(rel_type.to_string()).or_default();
        if let Some(source) = source.filter(|label| !label.is_empty()) {
            entry.0.insert(source.to_string());
        }
        if let Some(target) = target.filter(|label| !label.is_empty()) {
            entry.1.insert(target.to_string());
        }
    }

    /// Records a constraint.
    pub fn add_constraint(&mut self, constraint: ConstraintEntry) {
        if voyager_ogm::migrations::is_internal_migration_entity(&constraint.label_or_type) {
            return;
        }
        match constraint.entity {
            EntityKind::Node => self.add_label(constraint.label_or_type.clone()),
            EntityKind::Relationship => {
                self.add_relationship_type(constraint.label_or_type.clone())
            }
        }
        self.constraints.push(constraint);
    }

    /// Records an index.
    pub fn add_index(&mut self, index: IndexEntry) {
        if index
            .labels_or_types
            .iter()
            .any(|owner| voyager_ogm::migrations::is_internal_migration_entity(owner))
        {
            return;
        }
        for owner in &index.labels_or_types {
            match index.entity {
                EntityKind::Node => self.add_label(owner.clone()),
                EntityKind::Relationship => self.add_relationship_type(owner.clone()),
            }
        }
        self.indexes.push(index);
    }

    /// Records an index without creating a node label from the index row alone.
    ///
    /// Memgraph's `SHOW INDEX INFO` does not separate node and relationship
    /// property indexes reliably on empty labels, so node labels come only from
    /// label discovery and constraints.
    #[cfg(feature = "bolt")]
    pub(crate) fn add_index_without_creating_labels(&mut self, index: IndexEntry) {
        if index
            .labels_or_types
            .iter()
            .any(|owner| voyager_ogm::migrations::is_internal_migration_entity(owner))
        {
            return;
        }
        if index.entity == EntityKind::Relationship {
            for owner in &index.labels_or_types {
                self.add_relationship_type(owner.clone());
            }
        }
        self.indexes.push(index);
    }

    /// Records a declared column or property type (PostgreSQL), which wins
    /// over sampled types.
    pub fn declare_property_type(
        &mut self,
        entity: EntityKind,
        owner: &str,
        property: &str,
        type_name: &str,
    ) {
        self.add_property_type(entity, owner, property, None);
        self.declared_types.insert(
            (entity, owner.to_string(), property.to_string()),
            type_name.to_string(),
        );
    }

    /// Records a declared [`FieldType`] (preserving list element types) alongside
    /// the normalised base type name.
    pub fn declare_field_type(
        &mut self,
        entity: EntityKind,
        owner: &str,
        property: &str,
        base_type_name: &str,
        field_type: FieldType,
    ) {
        self.declare_property_type(entity, owner, property, base_type_name);
        self.declared_field_types.insert(
            (entity, owner.to_string(), property.to_string()),
            field_type,
        );
    }

    /// Attaches the PostgreSQL SQL/PGQ physical catalog block.
    pub fn set_physical(&mut self, physical: PgqPhysicalSchema) {
        self.physical = Some(physical);
    }

    /// Assembles the [`SchemaDocument`].
    pub fn finish(mut self, source: SourceInfo) -> SchemaDocument {
        let is_catalog_engine = source.engine.eq_ignore_ascii_case("postgresql");
        let doc_confidence = if is_catalog_engine {
            Confidence::Catalog
        } else {
            Confidence::Sampled
        };

        let mut constraints = std::mem::take(&mut self.constraints);
        if !is_catalog_engine {
            for c in &mut constraints {
                if c.confidence.is_none() {
                    c.confidence = Some(Confidence::Catalog);
                }
            }
        }
        constraints.sort();
        constraints.dedup();

        let mut indexes = std::mem::take(&mut self.indexes);
        if !is_catalog_engine {
            for idx in &mut indexes {
                if idx.confidence.is_none() {
                    idx.confidence = Some(Confidence::Catalog);
                }
            }
        }
        indexes.sort_by(|left, right| {
            (
                left.entity,
                &left.labels_or_types,
                &left.properties,
                &left.index_type,
                &left.name,
            )
                .cmp(&(
                    right.entity,
                    &right.labels_or_types,
                    &right.properties,
                    &right.index_type,
                    &right.name,
                ))
        });
        indexes.dedup();

        let nodes = self
            .labels
            .iter()
            .map(|label| {
                let properties = self.build_properties(
                    EntityKind::Node,
                    label,
                    self.node_types.get(label),
                    &constraints,
                    &indexes,
                );
                let primary_key = key_property(EntityKind::Node, label, &constraints);
                NodeEntry::new(label.clone(), vec![label.clone()])
                    .with_primary_key(primary_key)
                    .with_properties(properties)
            })
            .collect();

        let relationships = self
            .rel_types
            .iter()
            .map(|rel_type| {
                let properties = self.build_properties(
                    EntityKind::Relationship,
                    rel_type,
                    self.rel_types_props.get(rel_type),
                    &constraints,
                    &indexes,
                );
                let (source_labels, target_labels) = self
                    .endpoints
                    .get(rel_type)
                    .map(|(source, target)| {
                        (
                            source.iter().cloned().collect(),
                            target.iter().cloned().collect(),
                        )
                    })
                    .unwrap_or_default();
                RelationshipEntry::new(rel_type.clone(), rel_type.clone())
                    .with_endpoints(source_labels, target_labels)
                    .with_properties(properties)
            })
            .collect();

        SchemaDocument::new_observed(source.into(), doc_confidence)
            .with_nodes(nodes)
            .with_relationships(relationships)
            .with_constraints(constraints)
            .with_indexes(indexes)
            .with_physical(self.physical)
    }

    fn build_properties(
        &self,
        entity: EntityKind,
        owner: &str,
        sampled: Option<&BTreeMap<String, BTreeSet<String>>>,
        constraints: &[ConstraintEntry],
        indexes: &[IndexEntry],
    ) -> BTreeMap<String, PropertyEntry> {
        let mut properties: BTreeMap<String, PropertyEntry> = BTreeMap::new();

        if let Some(sampled) = sampled {
            for (name, types) in sampled {
                let mut property = PropertyEntry::new_observed(name);
                property.type_name = match types.len() {
                    0 => None,
                    1 => types.iter().next().cloned(),
                    _ => Some("ANY".to_string()),
                };
                if property.type_name.as_deref() == Some("LIST")
                    && let Some(fts) =
                        self.sampled_field_types
                            .get(&(entity, owner.to_string(), name.clone()))
                    && fts.len() == 1
                    && let Some(ft) = fts.iter().next()
                {
                    property.element_type = ft.list_element_type();
                }
                properties.insert(name.clone(), property);
            }
        }

        for constraint in constraints
            .iter()
            .filter(|c| c.entity == entity && c.label_or_type == owner)
        {
            for name in &constraint.properties {
                let property = properties
                    .entry(name.clone())
                    .or_insert_with(|| PropertyEntry::new_observed(name));
                let single = constraint.properties.len() == 1;
                match constraint.kind {
                    ConstraintKind::Unique => {
                        if single {
                            property.unique = true;
                        }
                    }
                    ConstraintKind::Exists => property.nullable = false,
                    ConstraintKind::Key => {
                        property.nullable = false;
                        if single {
                            property.unique = true;
                            property.primary_key = Some(true);
                        }
                    }
                    ConstraintKind::Type => {
                        if let Some(type_name) = &constraint.property_type {
                            let parsed = FieldType::parse_str(type_name);
                            property.type_name = Some(parsed.as_str().to_string());
                            property.element_type = parsed.list_element_type();
                        }
                    }
                    _ => {}
                }
            }
        }

        for index in indexes.iter().filter(|i| {
            i.entity == entity
                && i.labels_or_types.len() == 1
                && i.labels_or_types[0] == owner
                && !i.properties.is_empty()
        }) {
            for name in &index.properties {
                properties
                    .entry(name.clone())
                    .or_insert_with(|| PropertyEntry::new_observed(name));
            }
            if index.properties.len() != 1 || index.owning_constraint.is_some() {
                continue;
            }
            let name = &index.properties[0];
            let Some(property) = properties.get_mut(name) else {
                continue;
            };
            if index.index_type == "FULLTEXT" {
                continue;
            }
            if !property.indexed || property.index_type.as_deref() == Some("BTREE") {
                property.indexed = true;
                property.index_type = Some(index.index_type.clone());
            }
            if index.index_type == "VECTOR" {
                property.vector = Some(parse::vector_info(index));
            }
        }

        for ((kind, declared_owner, name), type_name) in &self.declared_types {
            if *kind == entity
                && declared_owner == owner
                && let Some(property) = properties.get_mut(name)
            {
                property.type_name = Some(type_name.clone());
                if let Some(ft) =
                    self.declared_field_types
                        .get(&(entity, declared_owner.clone(), name.clone()))
                {
                    property.element_type = ft.list_element_type();
                }
            }
        }

        properties
    }
}

fn key_property(
    entity: EntityKind,
    owner: &str,
    constraints: &[ConstraintEntry],
) -> Option<String> {
    constraints
        .iter()
        .find(|c| {
            c.entity == entity
                && c.label_or_type == owner
                && c.kind == ConstraintKind::Key
                && c.properties.len() == 1
        })
        .map(|c| c.properties[0].clone())
}

/// Describes an introspection error for users: core errors (such as
/// `UNSUPPORTED_FEATURE`) without the "Core compiler error" prefix.
pub fn describe_error(error: &NetError) -> String {
    match error {
        NetError::CoreError(inner) => inner.to_string(),
        other => other.to_string(),
    }
}

/// Error for an engine that has no live introspection.
pub(crate) fn unsupported(engine: &str, reason: &str) -> NetError {
    NetError::CoreError(voyager_ogm::Error::UnsupportedFeature {
        dialect: engine.to_string(),
        feature: format!("live schema introspection ({reason})"),
    })
}

/// Connects to `uri` and reads its graph schema.
///
/// Credentials come from `uri.auth`. Bolt connections choose Neo4j, Memgraph or
/// FalkorDB catalog queries from the handshake product. Opens one connection and
/// closes it before returning.
///
/// # Errors
///
/// Connection and query errors, and `UNSUPPORTED_FEATURE`
/// ([`voyager_ogm::Error::UnsupportedFeature`]) for Apache AGE, DuckDB, and a
/// protocol whose Cargo feature is disabled.
pub async fn introspect(uri: &ParsedUri, options: &IntrospectOptions) -> Result<GraphSchema> {
    // Without any protocol feature every branch below is an error.
    #[cfg(not(any(feature = "bolt", feature = "redis", feature = "postgres")))]
    let _ = options;
    match uri.protocol {
        DatabaseProtocol::Bolt => {
            #[cfg(feature = "bolt")]
            {
                cypher::introspect_bolt(uri, options).await
            }
            #[cfg(not(feature = "bolt"))]
            {
                Err(unsupported(
                    "Bolt",
                    "voyager-drivers was built without the `bolt` feature",
                ))
            }
        }
        DatabaseProtocol::Redis => {
            #[cfg(feature = "redis")]
            {
                cypher::introspect_falkordb(uri, options).await
            }
            #[cfg(not(feature = "redis"))]
            {
                Err(unsupported(
                    "FalkorDB",
                    "voyager-drivers was built without the `redis` feature",
                ))
            }
        }
        DatabaseProtocol::Postgres => {
            if uri.uses_age() {
                return Err(unsupported(
                    "Apache AGE",
                    "AGE stores properties as untyped agtype and reports indexes only as \
                     PostgreSQL expression indexes, so property types, constraints and \
                     indexes cannot be read without guessing",
                ));
            }
            #[cfg(feature = "postgres")]
            {
                pgq::introspect_pgq(uri, options).await
            }
            #[cfg(not(feature = "postgres"))]
            {
                Err(unsupported(
                    "PostgreSQL",
                    "voyager-drivers was built without the `postgres` feature",
                ))
            }
        }
        DatabaseProtocol::DuckDb => Err(unsupported(
            "DuckDB",
            "DuckDB is embedded and has no network connection",
        )),
        DatabaseProtocol::Relate => Err(unsupported(
            "Relate",
            "Relate is embedded and has no network connection",
        )),
        DatabaseProtocol::Mock => Err(unsupported(
            "Mock",
            "Mock endpoints have no live database schema",
        )),
    }
}

/// Whether a PostgreSQL URI explicitly targets Apache AGE: an `age://` scheme
/// (optionally behind a `voyager:` style prefix), `?age` or `?dialect=age`.
pub fn uses_age(uri: &ParsedUri) -> bool {
    uri.uses_age()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn age_uris_are_recognised() {
        for (raw, expected) in [
            ("age://postgres@localhost:5455/db", true),
            ("age+s://postgres@localhost:5455/db", true),
            ("age+ssc://postgres@localhost:5455/db", true),
            ("voyager:age://postgres@localhost:5455/db", true),
            ("voyager:age+s://postgres@localhost:5455/db", true),
            ("postgresql://postgres@localhost:5456/db?age", true),
            ("postgresql://postgres@localhost:5456/db?age=1", true),
            ("postgresql://postgres@localhost:5456/db?dialect=age", true),
            ("postgresql://postgres@localhost:5456/db?graph=g", false),
            (
                "postgresql://postgres@localhost:5456/db?graph_name=g",
                false,
            ),
            ("postgresql://postgres@localhost:5456/db", false),
        ] {
            let parsed = ParsedUri::parse(raw).expect("parse");
            assert_eq!(uses_age(&parsed), expected, "{raw}");
        }
    }

    #[tokio::test]
    async fn duckdb_is_unsupported() {
        let parsed = ParsedUri::parse("duckdb:///tmp/x.db").expect("parse");
        let error = introspect(&parsed, &IntrospectOptions::default())
            .await
            .expect_err("unsupported");
        assert_eq!(error.code(), voyager_ogm::ErrorCode::UnsupportedFeature);
        let message = describe_error(&error);
        assert!(
            message.starts_with("Dialect 'DuckDB' does not support"),
            "{message}"
        );
    }

    #[test]
    fn schema_builder_skips_internal_migration_bookkeeping() {
        let mut builder = SchemaBuilder::new();
        builder.add_label(voyager_ogm::migrations::MIGRATION_NODE_LABEL);
        builder.add_label(voyager_ogm::migrations::MIGRATION_LOCK_LABEL);
        builder.add_label(voyager_ogm::migrations::MIGRATION_PROGRESS_LABEL);
        builder.add_label("ZzMig120KeepLabel");
        builder.add_relationship_type("__VoyagerMigrationRel");
        builder.add_constraint(
            ConstraintEntry::new(
                EntityKind::Node,
                voyager_ogm::migrations::MIGRATION_LOCK_LABEL,
                vec!["lock_id".to_string()],
                ConstraintKind::Unique,
            )
            .with_engine_type("UNIQUENESS"),
        );
        builder.add_index(
            IndexEntry::new(
                EntityKind::Node,
                vec![voyager_ogm::migrations::MIGRATION_PG_TABLE.to_string()],
                vec!["id".to_string()],
                "BTREE",
            )
            .with_engine_type("BTREE"),
        );
        let doc = builder.finish(SourceInfo::new("neo4j", 1000));
        let labels: Vec<&str> = doc.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(labels, vec!["ZzMig120KeepLabel"]);
        assert!(doc.relationships.is_empty());
        assert!(doc.constraints.is_empty());
        assert!(doc.indexes.is_empty());
    }
}
