//! Unified Schema IR (`SchemaDocument`, Schema Spec v1).
//!
//! Defines the canonical, JSON-serializable schema representation shared by
//! declared OGM models (`SchemaRegistry`), live database introspection
//! (`voyager_drivers::introspect`), the CLI, and Python `export_schema` /
//! `introspect_schema`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Map, Value};

use crate::ast::LiteralValue;
use crate::error::{Error, Result};
use crate::schema::{
    FieldDescriptor, FieldType, IndexType, ModelBinding, NodeSchema, RelationshipDeclaration,
    RelationshipSchema, SchemaRegistry, deduplicate_labels, resolve_model_signature,
};

/// The major Schema Spec version produced and accepted by this crate.
pub const SCHEMA_SPEC_VERSION: u32 = 1;

/// Deserializes a present JSON value (including JSON `null`) into `Some(value)`.
///
/// Paired with `#[serde(default)]`, an absent key yields `None` while an
/// explicit `"default": null` yields `Some(Value::Null)`.
fn deserialize_present_value<'de, D>(
    deserializer: D,
) -> std::result::Result<Option<Value>, D::Error>
where
    D: Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

/// Whether a [`SchemaDocument`] was produced from declared models or observed
/// from a live database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    /// Exported from declared OGM models or a `SchemaRegistry`.
    Declared,
    /// Introspected from a live database catalog and/or sample.
    Observed,
}

/// How schema facts in a [`SchemaDocument`] or entry were obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    /// Fact comes from an authoritative model declaration or database catalog.
    Catalog,
    /// Fact was inferred by bounded sampling of graph data.
    Sampled,
}

/// Origin metadata for a [`SchemaDocument`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SchemaSource {
    /// Whether this document is `declared` or `observed`.
    pub kind: SourceKind,
    /// Target or observed engine (`neo4j`, `memgraph`, `falkordb`, `postgresql`, ...).
    pub engine: Option<String>,
    /// Server version reported by the database, if observed.
    pub server_version: Option<String>,
    /// Server edition (e.g. Neo4j `community` or `enterprise`), if observed.
    pub edition: Option<String>,
    /// Database, graph key, or property graph name, if applicable.
    pub database: Option<String>,
    /// Maximum entities sampled per label/type during introspection, if observed.
    pub sample_size: Option<usize>,
}

impl SchemaSource {
    /// Creates a source descriptor of `kind` with no engine metadata attached.
    pub fn new(kind: SourceKind) -> Self {
        Self {
            kind,
            engine: None,
            server_version: None,
            edition: None,
            database: None,
            sample_size: None,
        }
    }

    /// Creates a `declared` source descriptor with no target engine attached.
    pub fn declared() -> Self {
        Self::new(SourceKind::Declared)
    }

    /// Creates an `observed` source descriptor for a named engine.
    pub fn observed(engine: impl Into<String>) -> Self {
        Self::new(SourceKind::Observed).with_engine(Some(engine.into()))
    }

    /// Sets the target or observed engine name.
    pub fn with_engine(mut self, engine: Option<String>) -> Self {
        self.engine = engine;
        self
    }

    /// Sets the reported server version string.
    pub fn with_server_version(mut self, server_version: Option<String>) -> Self {
        self.server_version = server_version;
        self
    }

    /// Sets the server edition string.
    pub fn with_edition(mut self, edition: Option<String>) -> Self {
        self.edition = edition;
        self
    }

    /// Sets the database, graph key, or property graph name.
    pub fn with_database(mut self, database: Option<String>) -> Self {
        self.database = database;
        self
    }

    /// Sets the maximum entities sampled per label/type.
    pub fn with_sample_size(mut self, sample_size: Option<usize>) -> Self {
        self.sample_size = sample_size;
        self
    }
}

/// Whether a catalog entry applies to nodes or relationships.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntityKind {
    /// A node label.
    Node,
    /// A relationship type.
    Relationship,
}

/// Normalized constraint kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
#[non_exhaustive]
pub enum ConstraintKind {
    /// Uniqueness over the listed properties.
    Unique,
    /// Existence (`NOT NULL`) of each listed property.
    Exists,
    /// Key: uniqueness and existence (`NODE_KEY`, `PRIMARY KEY`).
    Key,
    /// Property value type constraint.
    Type,
}

/// A schema constraint entry on a label or relationship type.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[non_exhaustive]
pub struct ConstraintEntry {
    /// Node or relationship.
    pub entity: EntityKind,
    /// Constrained label or relationship type.
    pub label_or_type: String,
    /// Constrained properties in declaration order.
    pub properties: Vec<String>,
    /// Normalized constraint kind.
    pub kind: ConstraintKind,
    /// Normalized property type for `ConstraintKind::Type`.
    pub property_type: Option<String>,
    /// Database constraint name when named (never used for semantic matching).
    pub name: Option<String>,
    /// Engine-native or declared constraint type string.
    pub engine_type: String,
    /// Optional per-entry confidence override; falls back to document confidence when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<Confidence>,
}

impl ConstraintEntry {
    /// Creates a constraint catalog entry with default `engine_type = format!("{kind:?}")`.
    pub fn new(
        entity: EntityKind,
        label_or_type: impl Into<String>,
        properties: Vec<String>,
        kind: ConstraintKind,
    ) -> Self {
        Self {
            entity,
            label_or_type: label_or_type.into(),
            properties,
            kind,
            property_type: None,
            name: None,
            engine_type: format!("{kind:?}"),
            confidence: None,
        }
    }

    /// Sets the normalized property type for `ConstraintKind::Type`.
    pub fn with_property_type(mut self, property_type: Option<String>) -> Self {
        self.property_type = property_type;
        self
    }

    /// Sets the database constraint name.
    pub fn with_name(mut self, name: Option<String>) -> Self {
        self.name = name;
        self
    }

    /// Sets the engine-native or declared constraint type string.
    pub fn with_engine_type(mut self, engine_type: impl Into<String>) -> Self {
        self.engine_type = engine_type.into();
        self
    }

    /// Sets the per-entry confidence override.
    pub fn with_confidence(mut self, confidence: Option<Confidence>) -> Self {
        self.confidence = confidence;
        self
    }

    /// Returns the effective confidence for this constraint given the document confidence.
    pub fn effective_confidence(&self, doc_confidence: Confidence) -> Confidence {
        self.confidence.unwrap_or(doc_confidence)
    }
}

/// A secondary or constraint-backing index entry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct IndexEntry {
    /// Node or relationship.
    pub entity: EntityKind,
    /// Indexed labels or relationship types (empty for a token lookup index).
    pub labels_or_types: Vec<String>,
    /// Indexed properties in index order (empty for a label/type-only index).
    pub properties: Vec<String>,
    /// Normalized index kind (`BTREE`, `TEXT`, `POINT`, `VECTOR`, `FULLTEXT`, `LOOKUP`, `LABEL`).
    pub index_type: String,
    /// Database index name when named (never used for semantic matching).
    pub name: Option<String>,
    /// Name of the owning constraint if this index backs a constraint.
    pub owning_constraint: Option<String>,
    /// Engine-native or declared index type string.
    pub engine_type: String,
    /// Engine-specific index options (such as vector dimensions and similarity).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Value>,
    /// Optional per-entry confidence override; falls back to document confidence when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<Confidence>,
}

impl IndexEntry {
    /// Creates an index catalog entry with default `engine_type = index_type`.
    pub fn new(
        entity: EntityKind,
        labels_or_types: Vec<String>,
        properties: Vec<String>,
        index_type: impl Into<String>,
    ) -> Self {
        let index_type = index_type.into();
        Self {
            entity,
            labels_or_types,
            properties,
            engine_type: index_type.clone(),
            index_type,
            name: None,
            owning_constraint: None,
            options: None,
            confidence: None,
        }
    }

    /// Sets the database index name.
    pub fn with_name(mut self, name: Option<String>) -> Self {
        self.name = name;
        self
    }

    /// Sets the owning constraint name when this index backs a constraint.
    pub fn with_owning_constraint(mut self, owning_constraint: Option<String>) -> Self {
        self.owning_constraint = owning_constraint;
        self
    }

    /// Sets the engine-native or declared index type string.
    pub fn with_engine_type(mut self, engine_type: impl Into<String>) -> Self {
        self.engine_type = engine_type.into();
        self
    }

    /// Sets engine-specific index options.
    pub fn with_options(mut self, options: Option<Value>) -> Self {
        self.options = options;
        self
    }

    /// Sets the per-entry confidence override.
    pub fn with_confidence(mut self, confidence: Option<Confidence>) -> Self {
        self.confidence = confidence;
        self
    }

    /// Returns the effective confidence for this index given the document confidence.
    pub fn effective_confidence(&self, doc_confidence: Confidence) -> Confidence {
        self.confidence.unwrap_or(doc_confidence)
    }
}

/// Vector index settings attached to a property.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct VectorInfo {
    /// Embedding dimensionality, when known.
    pub dimensions: Option<i64>,
    /// Similarity metric (`cosine`, `euclidean`, `dot`), when known.
    pub similarity: Option<String>,
    /// Explicit index name, when known.
    pub index_name: Option<String>,
}

impl VectorInfo {
    /// Creates an empty vector index metadata descriptor.
    pub fn new() -> Self {
        Self {
            dimensions: None,
            similarity: None,
            index_name: None,
        }
    }

    /// Sets the embedding dimensionality.
    pub fn with_dimensions(mut self, dimensions: Option<i64>) -> Self {
        self.dimensions = dimensions;
        self
    }

    /// Sets the similarity metric.
    pub fn with_similarity(mut self, similarity: Option<String>) -> Self {
        self.similarity = similarity;
        self
    }

    /// Sets the explicit index name.
    pub fn with_index_name(mut self, index_name: Option<String>) -> Self {
        self.index_name = index_name;
        self
    }
}

impl Default for VectorInfo {
    fn default() -> Self {
        Self::new()
    }
}

/// A property descriptor within a [`NodeEntry`] or [`RelationshipEntry`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PropertyEntry {
    /// Database property name.
    pub name: String,
    /// Source attribute name in declared models, or `None` when observed.
    pub attribute: Option<String>,
    /// Canonical base type name (`STRING`, `INTEGER`, `FLOAT`, `BOOLEAN`, `DATE`,
    /// `TIME`, `DATETIME`, `DURATION`, `BYTES`, `POINT`, `LIST`, `MAP`, `ANY`, ...).
    #[serde(rename = "type")]
    pub type_name: Option<String>,
    /// Element type for typed lists (e.g. `"STRING"`, `"FLOAT"`, `"LIST<INTEGER>"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element_type: Option<String>,
    /// Whether null / missing values are allowed.
    pub nullable: bool,
    /// Whether this property is a single-property primary key (`None` if unknown).
    pub primary_key: Option<bool>,
    /// Whether this property has a single-property uniqueness constraint.
    pub unique: bool,
    /// Whether this property has a standalone secondary index.
    pub indexed: bool,
    /// Kind of that standalone index (`BTREE`, `TEXT`, `POINT`, `VECTOR`, ...).
    pub index_type: Option<String>,
    /// Human-readable description from model metadata, if any.
    pub description: Option<String>,
    /// Whether the declared field has a default or default factory (`None` when observed).
    pub has_default: Option<bool>,
    /// Static JSON-serializable default value, omitted when absent or dynamic.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_value"
    )]
    pub default: Option<Value>,
    /// Declared `Field` value constraints (`ge`, `gt`, `le`, `lt`, `min_length`,
    /// `max_length`, `pattern`, `choices`), or `None` when observed.
    pub constraints: Option<Map<String, Value>>,
    /// Vector index settings when backed by a vector index.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector: Option<VectorInfo>,
    /// Optional per-property confidence override; falls back to document confidence when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<Confidence>,
}

impl PropertyEntry {
    /// Creates an empty observed property entry with unknown type and nullable defaults.
    pub fn new_observed(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            attribute: None,
            type_name: None,
            element_type: None,
            nullable: true,
            primary_key: None,
            unique: false,
            indexed: false,
            index_type: None,
            description: None,
            has_default: None,
            default: None,
            constraints: None,
            vector: None,
            confidence: None,
        }
    }

    /// Reconstructs the [`FieldType`] from `type` and optional `element_type`.
    pub fn resolved_field_type(&self) -> Option<FieldType> {
        let base = self.type_name.as_deref()?;
        let parsed = FieldType::parse_str(base);
        if matches!(parsed, FieldType::List(ref inner) if matches!(inner.as_ref(), FieldType::Any))
            && let Some(ref elem) = self.element_type
        {
            return Some(FieldType::List(Box::new(FieldType::parse_str(elem))));
        }
        Some(parsed)
    }

    /// Sets the canonical base type name.
    pub fn with_type_name(mut self, type_name: Option<String>) -> Self {
        self.type_name = type_name;
        self
    }

    /// Sets the element type for typed lists.
    pub fn with_element_type(mut self, element_type: Option<String>) -> Self {
        self.element_type = element_type;
        self
    }

    /// Sets whether null / missing values are allowed.
    pub fn with_nullable(mut self, nullable: bool) -> Self {
        self.nullable = nullable;
        self
    }

    /// Sets whether this property is a single-property primary key.
    pub fn with_primary_key(mut self, primary_key: Option<bool>) -> Self {
        self.primary_key = primary_key;
        self
    }

    /// Sets whether this property has a single-property uniqueness constraint.
    pub fn with_unique(mut self, unique: bool) -> Self {
        self.unique = unique;
        self
    }

    /// Sets whether this property has a standalone secondary index.
    pub fn with_indexed(mut self, indexed: bool) -> Self {
        self.indexed = indexed;
        self
    }

    /// Sets the standalone index kind.
    pub fn with_index_type(mut self, index_type: Option<String>) -> Self {
        self.index_type = index_type;
        self
    }

    /// Sets the per-property confidence override.
    pub fn with_confidence(mut self, confidence: Option<Confidence>) -> Self {
        self.confidence = confidence;
        self
    }

    /// Returns the effective confidence for this property given the document confidence.
    pub fn effective_confidence(&self, doc_confidence: Confidence) -> Confidence {
        self.confidence.unwrap_or(doc_confidence)
    }
}

/// A node label / model entry in a [`SchemaDocument`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct NodeEntry {
    /// Model name (declared) or node label (observed).
    pub name: String,
    /// Module-qualified model identity when declared, else `None`.
    pub model: Option<String>,
    /// Node labels associated with this entry.
    pub labels: Vec<String>,
    /// Optional human-readable description.
    pub description: Option<String>,
    /// Single-property primary key name if known.
    pub primary_key: Option<String>,
    /// Property descriptors keyed by database property name.
    pub properties: BTreeMap<String, PropertyEntry>,
    /// Declarative relationship navigation attributes on declared models, else `None`.
    pub relationship_attributes: Option<Vec<RelationshipDeclaration>>,
    /// Optional per-node confidence override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<Confidence>,
}

impl NodeEntry {
    /// Creates a node schema entry with `name` and `labels`.
    pub fn new(name: impl Into<String>, labels: Vec<String>) -> Self {
        Self {
            name: name.into(),
            model: None,
            labels,
            description: None,
            primary_key: None,
            properties: BTreeMap::new(),
            relationship_attributes: None,
            confidence: None,
        }
    }

    /// Sets the module-qualified model identity.
    pub fn with_model(mut self, model: Option<String>) -> Self {
        self.model = model;
        self
    }

    /// Sets the human-readable description.
    pub fn with_description(mut self, description: Option<String>) -> Self {
        self.description = description;
        self
    }

    /// Sets the single-property primary key name.
    pub fn with_primary_key(mut self, primary_key: Option<String>) -> Self {
        self.primary_key = primary_key;
        self
    }

    /// Sets property descriptors keyed by database property name.
    pub fn with_properties(mut self, properties: BTreeMap<String, PropertyEntry>) -> Self {
        self.properties = properties;
        self
    }

    /// Sets declarative relationship navigation attributes.
    pub fn with_relationship_attributes(
        mut self,
        attrs: Option<Vec<RelationshipDeclaration>>,
    ) -> Self {
        self.relationship_attributes = attrs;
        self
    }

    /// Sets the per-node confidence override.
    pub fn with_confidence(mut self, confidence: Option<Confidence>) -> Self {
        self.confidence = confidence;
        self
    }

    /// Returns the effective confidence for this node entry.
    pub fn effective_confidence(&self, doc_confidence: Confidence) -> Confidence {
        self.confidence.unwrap_or(doc_confidence)
    }
}

/// A relationship type / model entry in a [`SchemaDocument`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RelationshipEntry {
    /// Model name (declared) or relationship type (observed).
    pub name: String,
    /// Module-qualified model identity when declared, else `None`.
    pub model: Option<String>,
    /// Graph relationship type name.
    #[serde(rename = "type")]
    pub type_name: String,
    /// Allowed or sampled source node labels.
    pub source_labels: Vec<String>,
    /// Allowed or sampled target node labels.
    pub target_labels: Vec<String>,
    /// Whether the relationship is directed.
    pub directed: bool,
    /// Optional human-readable description.
    pub description: Option<String>,
    /// Property descriptors keyed by database property name.
    pub properties: BTreeMap<String, PropertyEntry>,
    /// Optional per-relationship confidence override.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<Confidence>,
}

impl RelationshipEntry {
    /// Creates a directed relationship schema entry.
    pub fn new(name: impl Into<String>, type_name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            model: None,
            type_name: type_name.into(),
            source_labels: Vec::new(),
            target_labels: Vec::new(),
            directed: true,
            description: None,
            properties: BTreeMap::new(),
            confidence: None,
        }
    }

    /// Sets allowed or sampled source and target node labels.
    pub fn with_endpoints(
        mut self,
        source_labels: Vec<String>,
        target_labels: Vec<String>,
    ) -> Self {
        self.source_labels = source_labels;
        self.target_labels = target_labels;
        self
    }

    /// Sets whether the relationship is directed.
    pub fn with_directed(mut self, directed: bool) -> Self {
        self.directed = directed;
        self
    }

    /// Sets property descriptors keyed by database property name.
    pub fn with_properties(mut self, properties: BTreeMap<String, PropertyEntry>) -> Self {
        self.properties = properties;
        self
    }

    /// Sets the per-relationship confidence override.
    pub fn with_confidence(mut self, confidence: Option<Confidence>) -> Self {
        self.confidence = confidence;
        self
    }

    /// Returns the effective confidence for this relationship entry.
    pub fn effective_confidence(&self, doc_confidence: Confidence) -> Confidence {
        self.confidence.unwrap_or(doc_confidence)
    }
}

/// Kind of element table in a SQL/PGQ property graph (`pg_propgraph_element.pgekind`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PgqElementKind {
    /// Vertex element table (`'v'`).
    Vertex,
    /// Edge element table (`'e'`).
    Edge,
}

/// Physical mapping of one vertex or edge element from `pg_propgraph_element`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PgqElementMapping {
    /// Vertex or edge (`pgekind`).
    pub kind: PgqElementKind,
    /// Relation OID (`pgerelid`).
    pub relid: u64,
    /// Resolved relation name (`pgerelid::regclass::text`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub table: Option<String>,
    /// Element alias within the property graph (`pgealias`).
    pub alias: String,
    /// Labels attached to this element (`pg_propgraph_element_label`), sorted.
    pub labels: Vec<String>,
    /// Element key columns (`pgekey`).
    pub key: Vec<String>,
    /// Edge source key columns (`pgesrckey`).
    #[serde(default)]
    pub source_key: Vec<String>,
    /// Source vertex element alias (`pgesrcvertexid -> pgealias`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_alias: Option<String>,
    /// Referenced source vertex key columns (`pgesrcref`).
    #[serde(default)]
    pub source_ref: Vec<String>,
    /// Edge destination key columns (`pgedestkey`).
    #[serde(default)]
    pub destination_key: Vec<String>,
    /// Destination vertex element alias (`pgedestvertexid -> pgealias`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destination_alias: Option<String>,
    /// Referenced destination vertex key columns (`pgedestref`).
    #[serde(default)]
    pub destination_ref: Vec<String>,
}

impl PgqElementMapping {
    /// Creates a physical SQL/PGQ element mapping.
    pub fn new(
        kind: PgqElementKind,
        relid: u64,
        alias: impl Into<String>,
        labels: Vec<String>,
        key: Vec<String>,
    ) -> Self {
        Self {
            kind,
            relid,
            table: None,
            alias: alias.into(),
            labels,
            key,
            source_key: Vec::new(),
            source_alias: None,
            source_ref: Vec::new(),
            destination_key: Vec::new(),
            destination_alias: None,
            destination_ref: Vec::new(),
        }
    }

    /// Sets the resolved relation name.
    pub fn with_table(mut self, table: Option<String>) -> Self {
        self.table = table;
        self
    }

    /// Sets the source vertex edge mapping fields.
    pub fn with_source(
        mut self,
        source_key: Vec<String>,
        source_alias: Option<String>,
        source_ref: Vec<String>,
    ) -> Self {
        self.source_key = source_key;
        self.source_alias = source_alias;
        self.source_ref = source_ref;
        self
    }

    /// Sets the destination vertex edge mapping fields.
    pub fn with_destination(
        mut self,
        destination_key: Vec<String>,
        destination_alias: Option<String>,
        destination_ref: Vec<String>,
    ) -> Self {
        self.destination_key = destination_key;
        self.destination_alias = destination_alias;
        self.destination_ref = destination_ref;
        self
    }
}

/// Optional SQL/PGQ physical catalog block populated from `pg_propgraph_element`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PgqPhysicalSchema {
    /// Property graph name.
    pub graph: String,
    /// Element mappings ordered deterministically by kind and alias.
    pub elements: Vec<PgqElementMapping>,
}

impl PgqPhysicalSchema {
    /// Creates a physical SQL/PGQ catalog block for `graph`.
    pub fn new(graph: impl Into<String>, elements: Vec<PgqElementMapping>) -> Self {
        Self {
            graph: graph.into(),
            elements,
        }
    }
}

/// Per-property declared metadata supplied by language bindings (such as Python
/// `Field` constraints and static defaults) when building a declared [`SchemaDocument`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DeclaredPropertyExtras {
    /// Source language attribute name (when distinct from database property name).
    #[serde(default)]
    pub attribute: Option<String>,
    /// Whether the property has a default or default factory.
    #[serde(default)]
    pub has_default: Option<bool>,
    /// Explicit static JSON default (outer `Some` = present, inner `Value::Null` = explicit `None`).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_present_value"
    )]
    pub default: Option<Value>,
    /// Value constraint map (`ge`, `gt`, `le`, `lt`, `min_length`, `max_length`, `pattern`, `choices`).
    #[serde(default)]
    pub constraints: Option<Map<String, Value>>,
}

/// Per-model declared metadata supplied by language bindings when exporting a [`SchemaDocument`].
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DeclaredModelExtras {
    /// Module-qualified model identity string.
    #[serde(default)]
    pub model: Option<String>,
    /// Per-property extras keyed by database property name.
    #[serde(default)]
    pub properties: BTreeMap<String, DeclaredPropertyExtras>,
}

/// Canonical Schema Spec v1 document shared across declared models and live introspection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SchemaDocument {
    /// Schema specification major version (always `1`).
    pub schema_version: u32,
    /// Origin metadata (`declared` or `observed`).
    pub source: SchemaSource,
    /// Top-level confidence (`catalog` or `sampled`).
    pub confidence: Confidence,
    /// Node schemas / labels.
    pub nodes: Vec<NodeEntry>,
    /// Relationship schemas / types.
    pub relationships: Vec<RelationshipEntry>,
    /// Authoritative constraint catalog across nodes and relationships.
    pub constraints: Vec<ConstraintEntry>,
    /// Authoritative index catalog across nodes and relationships.
    pub indexes: Vec<IndexEntry>,
    /// Optional SQL/PGQ physical element mapping block (experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub physical: Option<PgqPhysicalSchema>,
}

impl SchemaDocument {
    /// Creates an empty declared [`SchemaDocument`] (`schema_version: 1`).
    pub fn new_declared() -> Self {
        Self {
            schema_version: SCHEMA_SPEC_VERSION,
            source: SchemaSource::declared(),
            confidence: Confidence::Catalog,
            nodes: Vec::new(),
            relationships: Vec::new(),
            constraints: Vec::new(),
            indexes: Vec::new(),
            physical: None,
        }
    }

    /// Creates an empty observed [`SchemaDocument`] (`schema_version: 1`).
    pub fn new_observed(source: SchemaSource, confidence: Confidence) -> Self {
        Self {
            schema_version: SCHEMA_SPEC_VERSION,
            source,
            confidence,
            nodes: Vec::new(),
            relationships: Vec::new(),
            constraints: Vec::new(),
            indexes: Vec::new(),
            physical: None,
        }
    }

    /// Sets node entries.
    pub fn with_nodes(mut self, nodes: Vec<NodeEntry>) -> Self {
        self.nodes = nodes;
        self
    }

    /// Sets relationship entries.
    pub fn with_relationships(mut self, relationships: Vec<RelationshipEntry>) -> Self {
        self.relationships = relationships;
        self
    }

    /// Sets constraint entries.
    pub fn with_constraints(mut self, constraints: Vec<ConstraintEntry>) -> Self {
        self.constraints = constraints;
        self
    }

    /// Sets index entries.
    pub fn with_indexes(mut self, indexes: Vec<IndexEntry>) -> Self {
        self.indexes = indexes;
        self
    }

    /// Sets optional SQL/PGQ physical catalog block.
    pub fn with_physical(mut self, physical: Option<PgqPhysicalSchema>) -> Self {
        self.physical = physical;
        self
    }

    /// Resolves a loaded label set to the node entry with the largest matching required signature.
    ///
    /// Every declared label on an entry must be present in `labels`; matching is exact
    /// and case-sensitive. Entries with no labels are not candidates, and document
    /// order never breaks a tie. The returned binding carries the entry's model identity
    /// when it declares one, otherwise its name.
    ///
    /// # Errors
    /// Returns [`Error::AmbiguousModel`] when two or more entries tie on signature size,
    /// naming every sorted candidate identity. Returns `Ok(None)` for an unmapped label set.
    pub fn resolve_signature(&self, labels: &[&str]) -> Result<Option<ModelBinding>> {
        resolve_model_signature(
            labels,
            self.nodes.iter().map(|entry| {
                (
                    entry.model.as_deref(),
                    entry.name.as_str(),
                    entry.labels.as_slice(),
                    entry.primary_key.as_deref(),
                )
            }),
        )
    }

    /// Validates structural invariants of this document (version, non-empty names,
    /// and valid constraint/index references).
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != SCHEMA_SPEC_VERSION {
            return Err(Error::InvalidSchema(format!(
                "Unsupported schema_version {}; expected {SCHEMA_SPEC_VERSION}",
                self.schema_version
            )));
        }
        for node in &self.nodes {
            if node.name.trim().is_empty() {
                return Err(Error::InvalidSchema(
                    "Node entry name in schema document must not be empty".to_string(),
                ));
            }
        }
        for rel in &self.relationships {
            if rel.name.trim().is_empty() || rel.type_name.trim().is_empty() {
                return Err(Error::InvalidSchema(
                    "Relationship entry name and type in schema document must not be empty"
                        .to_string(),
                ));
            }
        }
        Ok(())
    }

    /// Parses and validates a JSON-serialized [`SchemaDocument`].
    pub fn from_json_str(json_str: &str) -> Result<Self> {
        let doc: Self = serde_json::from_str(json_str)
            .map_err(|err| Error::InvalidSchema(format!("Invalid Schema Spec v1 JSON: {err}")))?;
        doc.validate()?;
        Ok(doc)
    }

    /// Serializes this document to a compact JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        serde_json::to_string(self).map_err(|err| Error::SchemaError(err.to_string()))
    }

    /// Converts this document to a [`serde_json::Value`].
    pub fn to_json_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }

    /// Builds a declared [`SchemaDocument`] from a [`SchemaRegistry`] snapshot.
    pub fn from_registry(registry: &SchemaRegistry) -> Self {
        Self::from_registry_with_extras(registry, &BTreeMap::new())
    }

    /// Builds a declared [`SchemaDocument`] from a [`SchemaRegistry`] using registration
    /// order and optional per-model language-binding extras.
    pub fn from_registry_with_extras(
        registry: &SchemaRegistry,
        extras: &BTreeMap<String, DeclaredModelExtras>,
    ) -> Self {
        let ordered_nodes = registry.ordered_node_schemas();
        let ordered_rels = registry.ordered_relationship_schemas();

        let node_refs: Vec<(Option<&str>, &NodeSchema)> = ordered_nodes
            .iter()
            .map(|(id, node)| (Some(id.as_str()), node))
            .collect();
        let rel_refs: Vec<(Option<&str>, &RelationshipSchema)> = ordered_rels
            .iter()
            .map(|(id, rel)| (Some(id.as_str()), rel))
            .collect();

        Self::from_schemas(&node_refs, &rel_refs, extras)
    }

    /// Builds a declared [`SchemaDocument`] from explicit node and relationship schemas.
    pub fn from_schemas(
        nodes: &[(Option<&str>, &NodeSchema)],
        relationships: &[(Option<&str>, &RelationshipSchema)],
        extras: &BTreeMap<String, DeclaredModelExtras>,
    ) -> Self {
        let mut doc = Self::new_declared();
        let mut constraint_dedup: BTreeSet<ConstraintEntry> = BTreeSet::new();
        let mut indexes: Vec<IndexEntry> = Vec::new();

        for (model_id, node) in nodes {
            let model_extras = model_id.and_then(|id| extras.get(id));
            let primary_label = node.primary_label();
            let mut properties = BTreeMap::new();

            for field in node.fields.values() {
                let prop_extras = model_extras.and_then(|m| m.properties.get(&field.name));
                properties.insert(
                    field.name.clone(),
                    declared_property_entry(field, prop_extras),
                );
                collect_field_constraints_and_indexes(
                    EntityKind::Node,
                    primary_label,
                    field,
                    &mut constraint_dedup,
                    &mut indexes,
                );
            }

            for ft in &node.fulltext_indexes {
                indexes.push(declared_fulltext_index(
                    EntityKind::Node,
                    primary_label,
                    &ft.name,
                    &ft.properties,
                    ft.analyzer.as_deref(),
                ));
            }

            doc.nodes.push(NodeEntry {
                name: node.name.clone(),
                model: model_extras
                    .and_then(|m| m.model.clone())
                    .or_else(|| model_id.map(str::to_string)),
                labels: deduplicate_labels(&node.labels),
                description: node.description.clone(),
                primary_key: node.primary_key.clone(),
                properties,
                relationship_attributes: Some(node.relationship_declarations.clone()),
                confidence: None,
            });
        }

        for (model_id, rel) in relationships {
            let model_extras = model_id.and_then(|id| extras.get(id));
            let mut properties = BTreeMap::new();

            for field in rel.fields.values() {
                let prop_extras = model_extras.and_then(|m| m.properties.get(&field.name));
                properties.insert(
                    field.name.clone(),
                    declared_property_entry(field, prop_extras),
                );
                collect_field_constraints_and_indexes(
                    EntityKind::Relationship,
                    &rel.type_name,
                    field,
                    &mut constraint_dedup,
                    &mut indexes,
                );
            }

            for ft in &rel.fulltext_indexes {
                indexes.push(declared_fulltext_index(
                    EntityKind::Relationship,
                    &rel.type_name,
                    &ft.name,
                    &ft.properties,
                    ft.analyzer.as_deref(),
                ));
            }

            doc.relationships.push(RelationshipEntry {
                name: rel.name.clone(),
                model: model_extras
                    .and_then(|m| m.model.clone())
                    .or_else(|| model_id.map(str::to_string)),
                type_name: rel.type_name.clone(),
                source_labels: rel.source_labels.clone(),
                target_labels: rel.target_labels.clone(),
                directed: rel.directed,
                description: rel.description.clone(),
                properties,
                confidence: None,
            });
        }

        doc.constraints = constraint_dedup.into_iter().collect();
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
        doc.indexes = indexes;
        doc
    }
}

fn literal_to_json_value(lit: &LiteralValue) -> Option<Value> {
    match lit {
        LiteralValue::Null => Some(Value::Null),
        LiteralValue::Bool(b) => Some(Value::Bool(*b)),
        LiteralValue::Int64(i) => Some(Value::from(*i)),
        LiteralValue::Float64(f) => serde_json::Number::from_f64(*f).map(Value::Number),
        LiteralValue::String(s) => Some(Value::String(s.clone())),
        LiteralValue::List(items) => items
            .iter()
            .map(literal_to_json_value)
            .collect::<Option<Vec<Value>>>()
            .map(Value::Array),
        LiteralValue::Map(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                out.insert(k.clone(), literal_to_json_value(v)?);
            }
            Some(Value::Object(out))
        }
        LiteralValue::ParameterRef(_) => None,
        LiteralValue::Date(value)
        | LiteralValue::DateTime(value)
        | LiteralValue::LocalDateTime(value)
        | LiteralValue::Time(value)
        | LiteralValue::LocalTime(value)
        | LiteralValue::Duration(value) => Some(Value::String(value.clone())),
        LiteralValue::Point2D { srid, x, y } => point_to_json_value(*srid, *x, *y, None),
        LiteralValue::Point3D { srid, x, y, z } => point_to_json_value(*srid, *x, *y, Some(*z)),
    }
}

/// Serialises a point with the same openCypher `point({...})` map the spec
/// export and the drivers bind, so a schema-IR default and a query parameter
/// use one shape.
fn point_to_json_value(srid: u32, x: f64, y: f64, z: Option<f64>) -> Option<Value> {
    let (x_key, y_key, z_key) = if matches!(srid, 4326 | 4979) {
        ("longitude", "latitude", "height")
    } else {
        ("x", "y", "z")
    };
    let mut out = Map::new();
    out.insert(
        x_key.to_string(),
        serde_json::Number::from_f64(x).map(Value::Number)?,
    );
    out.insert(
        y_key.to_string(),
        serde_json::Number::from_f64(y).map(Value::Number)?,
    );
    if let Some(z) = z {
        out.insert(
            z_key.to_string(),
            serde_json::Number::from_f64(z).map(Value::Number)?,
        );
    }
    Some(Value::Object(out))
}

fn declared_property_entry(
    field: &FieldDescriptor,
    extras: Option<&DeclaredPropertyExtras>,
) -> PropertyEntry {
    let default = match extras {
        Some(extra) => extra.default.clone(),
        None => field.default_value.as_ref().and_then(literal_to_json_value),
    };
    let has_default = extras
        .and_then(|e| e.has_default)
        .unwrap_or_else(|| field.default_value.is_some());
    let attribute = extras
        .and_then(|e| e.attribute.clone())
        .unwrap_or_else(|| field.name.clone());
    let constraints = extras
        .and_then(|e| e.constraints.clone())
        .unwrap_or_default();
    let vector = field.vector_config.as_ref().map(|vc| VectorInfo {
        dimensions: Some(vc.dimensions as i64),
        similarity: Some(vc.similarity.as_str().to_string()),
        index_name: vc.index_name.clone(),
    });

    PropertyEntry {
        name: field.name.clone(),
        attribute: Some(attribute),
        type_name: Some(field.field_type.as_str().to_string()),
        element_type: field.field_type.list_element_type(),
        nullable: field.nullable,
        primary_key: Some(field.primary_key),
        unique: field.unique,
        indexed: field.indexed,
        index_type: field.index_type.map(|it| it.as_str().to_string()),
        description: field.description.clone(),
        has_default: Some(has_default),
        default,
        constraints: Some(constraints),
        vector,
        confidence: None,
    }
}

fn collect_field_constraints_and_indexes(
    entity: EntityKind,
    owner: &str,
    field: &FieldDescriptor,
    constraints: &mut BTreeSet<ConstraintEntry>,
    indexes: &mut Vec<IndexEntry>,
) {
    if field.primary_key {
        constraints.insert(ConstraintEntry {
            entity,
            label_or_type: owner.to_string(),
            properties: vec![field.name.clone()],
            kind: ConstraintKind::Key,
            property_type: None,
            name: None,
            engine_type: "PRIMARY_KEY".to_string(),
            confidence: None,
        });
    } else if field.unique {
        constraints.insert(ConstraintEntry {
            entity,
            label_or_type: owner.to_string(),
            properties: vec![field.name.clone()],
            kind: ConstraintKind::Unique,
            property_type: None,
            name: None,
            engine_type: "UNIQUE".to_string(),
            confidence: None,
        });
    }

    if !field.primary_key && field.emits_existence_constraint() {
        constraints.insert(ConstraintEntry {
            entity,
            label_or_type: owner.to_string(),
            properties: vec![field.name.clone()],
            kind: ConstraintKind::Exists,
            property_type: None,
            name: None,
            engine_type: "NOT NULL".to_string(),
            confidence: None,
        });
    }

    if field.indexed && !field.primary_key && !field.unique {
        let index_type = field.index_type.unwrap_or(IndexType::BTree);
        let (name, options) = if let Some(ref vc) = field.vector_config {
            let mut opts = Map::new();
            opts.insert("dimensions".to_string(), Value::from(vc.dimensions as u64));
            opts.insert(
                "similarity".to_string(),
                Value::String(vc.similarity.as_str().to_string()),
            );
            (vc.index_name.clone(), Some(Value::Object(opts)))
        } else {
            (None, None)
        };
        indexes.push(IndexEntry {
            entity,
            labels_or_types: vec![owner.to_string()],
            properties: vec![field.name.clone()],
            index_type: index_type.as_str().to_string(),
            name,
            owning_constraint: None,
            engine_type: index_type.as_str().to_string(),
            options,
            confidence: None,
        });
    }
}

fn declared_fulltext_index(
    entity: EntityKind,
    owner: &str,
    name: &str,
    properties: &[String],
    analyzer: Option<&str>,
) -> IndexEntry {
    let options = analyzer.map(|a| {
        let mut opts = Map::new();
        opts.insert("analyzer".to_string(), Value::String(a.to_string()));
        Value::Object(opts)
    });
    IndexEntry {
        entity,
        labels_or_types: vec![owner.to_string()],
        properties: properties.to_vec(),
        index_type: "FULLTEXT".to_string(),
        name: (!name.is_empty()).then(|| name.to_string()),
        owning_constraint: None,
        engine_type: "FULLTEXT".to_string(),
        options,
        confidence: None,
    }
}
