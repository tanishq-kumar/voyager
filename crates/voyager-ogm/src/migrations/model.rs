//! Data model for versioned schema migrations, validation/lint reports, and drift reports.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::schema::{
    FieldDescriptor, FieldType, FullTextIndexConfig, IndexType, NodeSchema, RelationshipSchema,
    VectorIndexConfig, VectorSimilarity,
};
use crate::schema_diff::{DiffChangeKind, DiffSeverity, EngineTarget, SchemaChange, SchemaDiff};
use crate::schema_ir::{ConstraintKind, EntityKind, SchemaDocument, VectorInfo};

/// Schema migration format version (`1`).
pub const MIGRATION_SCHEMA_VERSION: u32 = 1;

/// Bookkeeping node label prefix hidden from introspection and drift reports.
pub const MIGRATION_NODE_LABEL_PREFIX: &str = "__VoyagerMigration";
/// Primary bookkeeping node label for applied revisions on graph engines.
pub const MIGRATION_NODE_LABEL: &str = "__VoyagerMigration";
/// Lease lock node label on graph engines.
pub const MIGRATION_LOCK_LABEL: &str = "__VoyagerMigrationLock";
/// Per-step progress node label on graph engines.
pub const MIGRATION_PROGRESS_LABEL: &str = "__VoyagerMigrationProgress";

/// Bookkeeping table prefix hidden from introspection and drift reports on PostgreSQL.
pub const MIGRATION_PG_TABLE_PREFIX: &str = "__voyager_migration";
/// Applied revisions table on PostgreSQL.
pub const MIGRATION_PG_TABLE: &str = "__voyager_migrations";
/// Lease lock table on PostgreSQL.
pub const MIGRATION_PG_LOCK_TABLE: &str = "__voyager_migration_lock";
/// Per-step progress table on PostgreSQL.
pub const MIGRATION_PG_PROGRESS_TABLE: &str = "__voyager_migration_progress";

/// Returns `true` when `name` identifies an internal migration bookkeeping label or table.
pub fn is_internal_migration_entity(name: &str) -> bool {
    name.starts_with(MIGRATION_NODE_LABEL_PREFIX)
        || name
            .to_ascii_lowercase()
            .starts_with(MIGRATION_PG_TABLE_PREFIX)
}

/// Direction of a migration plan or execution run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MigrationDirection {
    /// Apply pending forward revisions (`upgrade`).
    Upgrade,
    /// Roll back applied revisions (`downgrade`).
    Downgrade,
}

impl MigrationDirection {
    /// Canonical lowercase string.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Upgrade => "upgrade",
            Self::Downgrade => "downgrade",
        }
    }
}

impl fmt::Display for MigrationDirection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Guardrail safety classification for a migration step or plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StepSafety {
    /// Purely additive, non-breaking schema change.
    Safe,
    /// Potentially data-dependent or opaque change (e.g. constraints on existing data or raw DDL).
    Caution,
    /// Data-losing or schema-dropping change (drops labels, tables, properties, constraints, indexes).
    Destructive,
}

impl StepSafety {
    /// Canonical lowercase label.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Safe => "safe",
            Self::Caution => "caution",
            Self::Destructive => "destructive",
        }
    }
}

impl fmt::Display for StepSafety {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn default_true() -> bool {
    true
}

fn default_migration_version() -> u32 {
    MIGRATION_SCHEMA_VERSION
}

/// Portable property specification inside a `create_node`, `create_relationship`, or `add_property` step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PropertyStepSpec {
    /// Canonical property type (`STRING`, `INTEGER`, `FLOAT`, `BOOLEAN`, `LIST<FLOAT>`, ...).
    #[serde(rename = "type", default, skip_serializing_if = "Option::is_none")]
    pub type_name: Option<String>,
    /// Optional element type for typed `LIST` properties.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub element_type: Option<String>,
    /// Whether nulls are allowed (defaults to `true`).
    #[serde(default = "default_true")]
    pub nullable: bool,
    /// Whether this property is the entity's primary key.
    #[serde(default)]
    pub primary_key: bool,
    /// Whether this property has a uniqueness constraint.
    #[serde(default)]
    pub unique: bool,
    /// Whether this property has a standalone secondary index.
    #[serde(default)]
    pub indexed: bool,
    /// Index kind (`BTREE`, `TEXT`, `POINT`, `VECTOR`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_type: Option<String>,
    /// Optional vector index configuration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector: Option<VectorInfo>,
    /// Whether to emit a property type constraint on engines that support them.
    #[serde(default)]
    pub type_constraint: bool,
    /// Optional human-readable description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl Default for PropertyStepSpec {
    fn default() -> Self {
        Self {
            type_name: None,
            element_type: None,
            nullable: true,
            primary_key: false,
            unique: false,
            indexed: false,
            index_type: None,
            vector: None,
            type_constraint: false,
            description: None,
        }
    }
}

impl PropertyStepSpec {
    /// Creates an empty nullable property specification.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets the canonical property type name.
    pub fn with_type_name(mut self, type_name: impl Into<String>) -> Self {
        self.type_name = Some(type_name.into());
        self
    }

    /// Sets the optional element type for typed `LIST` properties.
    pub fn with_element_type(mut self, element_type: impl Into<String>) -> Self {
        self.element_type = Some(element_type.into());
        self
    }

    /// Sets whether null values are allowed.
    pub fn with_nullable(mut self, nullable: bool) -> Self {
        self.nullable = nullable;
        self
    }

    /// Sets whether this property is a primary key.
    pub fn with_primary_key(mut self, primary_key: bool) -> Self {
        self.primary_key = primary_key;
        self
    }

    /// Sets whether this property has a uniqueness constraint.
    pub fn with_unique(mut self, unique: bool) -> Self {
        self.unique = unique;
        self
    }

    /// Sets whether this property has a standalone secondary index.
    pub fn with_indexed(mut self, indexed: bool) -> Self {
        self.indexed = indexed;
        self
    }

    /// Sets the secondary index kind (`BTREE`, `TEXT`, `POINT`, `VECTOR`).
    pub fn with_index_type(mut self, index_type: impl Into<String>) -> Self {
        self.index_type = Some(index_type.into());
        self
    }

    /// Sets the vector index configuration.
    pub fn with_vector(mut self, vector: VectorInfo) -> Self {
        self.vector = Some(vector);
        self
    }

    /// Sets whether to emit a property type constraint.
    pub fn with_type_constraint(mut self, type_constraint: bool) -> Self {
        self.type_constraint = type_constraint;
        self
    }

    /// Sets an optional human-readable description.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Resolves the canonical [`FieldType`].
    pub fn resolved_field_type(&self) -> FieldType {
        let Some(base) = self.type_name.as_deref() else {
            return FieldType::Any;
        };
        let parsed = FieldType::parse_str(base);
        if matches!(parsed, FieldType::List(ref inner) if matches!(inner.as_ref(), FieldType::Any))
            && let Some(ref elem) = self.element_type
        {
            return FieldType::List(Box::new(FieldType::parse_str(elem)));
        }
        parsed
    }

    /// Converts to a [`FieldDescriptor`] for the existing DDL emitters.
    pub fn to_field_descriptor(&self, prop_name: &str) -> FieldDescriptor {
        let mut fd = FieldDescriptor::new(prop_name, self.resolved_field_type());
        if !self.nullable {
            fd = fd.nullable(false);
        }
        if self.primary_key {
            fd = fd.primary_key();
        }
        if self.unique {
            fd = fd.unique();
        }
        if self.indexed {
            let idx_kind = self
                .index_type
                .as_deref()
                .and_then(IndexType::parse_str)
                .unwrap_or(IndexType::BTree);
            fd = fd.with_index_type(idx_kind);
        }
        if let Some(ref vec_info) = self.vector {
            let dims = vec_info.dimensions.unwrap_or(1536).max(1) as usize;
            let sim = vec_info
                .similarity
                .as_deref()
                .and_then(VectorSimilarity::parse_str)
                .unwrap_or(VectorSimilarity::Cosine);
            fd = fd.with_vector_index(dims, sim, vec_info.index_name.clone());
        } else if fd.index_type == Some(IndexType::Vector) && fd.vector_config.is_none() {
            fd.vector_config = Some(VectorIndexConfig::new(1536, VectorSimilarity::Cosine));
        }
        if let Some(ref desc) = self.description {
            fd = fd.with_description(desc.clone());
        }
        fd
    }
}

/// Full-text index spec in portable migration JSON.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct FullTextStepSpec {
    /// Optional explicit index name.
    #[serde(default)]
    pub name: String,
    /// Properties covered by the full-text index.
    pub properties: Vec<String>,
    /// Optional analyzer name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analyzer: Option<String>,
}

impl FullTextStepSpec {
    /// Creates a full-text index specification for `properties`.
    pub fn new(name: impl Into<String>, properties: Vec<String>) -> Self {
        Self {
            name: name.into(),
            properties,
            analyzer: None,
        }
    }

    /// Sets the optional analyzer name.
    pub fn with_analyzer(mut self, analyzer: impl Into<String>) -> Self {
        self.analyzer = Some(analyzer.into());
        self
    }
}

impl From<&FullTextStepSpec> for FullTextIndexConfig {
    fn from(spec: &FullTextStepSpec) -> Self {
        let mut cfg = Self::new(spec.name.clone(), spec.properties.clone());
        if let Some(ref analyzer) = spec.analyzer {
            cfg = cfg.with_analyzer(analyzer.clone());
        }
        cfg
    }
}

/// Portable node declaration used by `create_node` / `drop_node`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct NodeStepSpec {
    /// Model or primary label name.
    pub name: String,
    /// Node labels (defaults to `[name]`).
    #[serde(default)]
    pub labels: Vec<String>,
    /// Optional single-property primary key name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub primary_key: Option<String>,
    /// Property descriptors keyed by property name.
    #[serde(default)]
    pub properties: BTreeMap<String, PropertyStepSpec>,
    /// Optional full-text index specs.
    #[serde(default)]
    pub fulltext_indexes: Vec<FullTextStepSpec>,
    /// Optional description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl NodeStepSpec {
    /// Creates a node declaration with `name` and default `[name]` labels.
    pub fn new(name: impl Into<String>) -> Self {
        let name = name.into();
        Self {
            labels: vec![name.clone()],
            name,
            primary_key: None,
            properties: BTreeMap::new(),
            fulltext_indexes: Vec::new(),
            description: None,
        }
    }

    /// Sets explicit node labels.
    pub fn with_labels(mut self, labels: Vec<String>) -> Self {
        self.labels = labels;
        self
    }

    /// Sets the single-property primary key name.
    pub fn with_primary_key(mut self, primary_key: Option<String>) -> Self {
        self.primary_key = primary_key;
        self
    }

    /// Sets the property specifications keyed by property name.
    pub fn with_properties(mut self, properties: BTreeMap<String, PropertyStepSpec>) -> Self {
        self.properties = properties;
        self
    }

    /// Sets full-text index specifications.
    pub fn with_fulltext_indexes(mut self, fulltext_indexes: Vec<FullTextStepSpec>) -> Self {
        self.fulltext_indexes = fulltext_indexes;
        self
    }

    /// Sets an optional description.
    pub fn with_description(mut self, description: Option<String>) -> Self {
        self.description = description;
        self
    }

    /// Primary label for DDL targeting.
    pub fn primary_label(&self) -> &str {
        self.labels
            .first()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(self.name.as_str())
    }

    /// Converts to a [`NodeSchema`] for DDL emission.
    pub fn to_node_schema(&self) -> NodeSchema {
        let labels = if self.labels.is_empty() {
            vec![self.name.clone()]
        } else {
            self.labels.clone()
        };
        let mut schema = NodeSchema::new(self.name.clone(), labels);
        if let Some(ref desc) = self.description {
            schema = schema.with_description(desc.clone());
        }
        for (prop_name, prop_spec) in &self.properties {
            let mut fd = prop_spec.to_field_descriptor(prop_name);
            if self.primary_key.as_deref() == Some(prop_name.as_str()) {
                fd = fd.primary_key();
            }
            schema = schema.with_field(fd);
        }
        if schema.primary_key.is_none() {
            schema.primary_key = self.primary_key.clone();
        }
        for ft in &self.fulltext_indexes {
            schema = schema.with_fulltext_index(FullTextIndexConfig::from(ft));
        }
        schema
    }
}

/// Portable relationship declaration used by `create_relationship` / `drop_relationship`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct RelationshipStepSpec {
    /// Model or relationship name.
    pub name: String,
    /// Graph relationship type name (defaults to `name` when omitted).
    #[serde(rename = "type", default)]
    pub type_name: String,
    /// Allowed source labels.
    #[serde(default)]
    pub source_labels: Vec<String>,
    /// Allowed target labels.
    #[serde(default)]
    pub target_labels: Vec<String>,
    /// Directed flag (defaults to `true`).
    #[serde(default = "default_true")]
    pub directed: bool,
    /// Property descriptors keyed by property name.
    #[serde(default)]
    pub properties: BTreeMap<String, PropertyStepSpec>,
    /// Optional full-text index specs.
    #[serde(default)]
    pub fulltext_indexes: Vec<FullTextStepSpec>,
    /// Optional description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

impl RelationshipStepSpec {
    /// Creates a directed relationship declaration with `name`.
    pub fn new(name: impl Into<String>) -> Self {
        let name = name.into();
        Self {
            type_name: name.clone(),
            name,
            source_labels: Vec::new(),
            target_labels: Vec::new(),
            directed: true,
            properties: BTreeMap::new(),
            fulltext_indexes: Vec::new(),
            description: None,
        }
    }

    /// Sets the graph relationship type name.
    pub fn with_type_name(mut self, type_name: impl Into<String>) -> Self {
        self.type_name = type_name.into();
        self
    }

    /// Sets allowed source and target labels.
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

    /// Sets the property specifications keyed by property name.
    pub fn with_properties(mut self, properties: BTreeMap<String, PropertyStepSpec>) -> Self {
        self.properties = properties;
        self
    }

    /// Sets full-text index specifications.
    pub fn with_fulltext_indexes(mut self, fulltext_indexes: Vec<FullTextStepSpec>) -> Self {
        self.fulltext_indexes = fulltext_indexes;
        self
    }

    /// Sets an optional description.
    pub fn with_description(mut self, description: Option<String>) -> Self {
        self.description = description;
        self
    }

    /// Resolved relationship type name.
    pub fn resolved_type_name(&self) -> &str {
        if self.type_name.is_empty() {
            &self.name
        } else {
            &self.type_name
        }
    }

    /// Converts to a [`RelationshipSchema`] for DDL emission.
    pub fn to_relationship_schema(&self) -> RelationshipSchema {
        let mut schema = RelationshipSchema::new(self.name.clone(), self.resolved_type_name())
            .with_endpoints(self.source_labels.clone(), self.target_labels.clone())
            .directed(self.directed);
        if let Some(ref desc) = self.description {
            schema = schema.with_description(desc.clone());
        }
        for (prop_name, prop_spec) in &self.properties {
            schema = schema.with_field(prop_spec.to_field_descriptor(prop_name));
        }
        for ft in &self.fulltext_indexes {
            schema = schema.with_fulltext_index(FullTextIndexConfig::from(ft));
        }
        schema
    }
}

/// One declarative or opt-in raw migration step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[non_exhaustive]
pub enum MigrationStep {
    /// Create a node label/table along with its constraints and indexes.
    CreateNode(NodeStepSpec),
    /// Drop a node label/table's constraints, indexes, and relational table.
    DropNode(NodeStepSpec),
    /// Create a relationship type/table along with its constraints and indexes.
    CreateRelationship(RelationshipStepSpec),
    /// Drop a relationship type/table's constraints, indexes, and relational table.
    DropRelationship(RelationshipStepSpec),
    /// Add a property (column on SQL, constraint/index on graph engines if specified).
    AddProperty {
        /// Node or relationship.
        entity: EntityKind,
        /// Target label or relationship type.
        label_or_type: String,
        /// Property name.
        property: String,
        /// Property attributes.
        #[serde(flatten)]
        spec: PropertyStepSpec,
    },
    /// Drop a property (and any constraint/index or SQL column for it).
    DropProperty {
        /// Node or relationship.
        entity: EntityKind,
        /// Target label or relationship type.
        label_or_type: String,
        /// Property name.
        property: String,
    },
    /// Add a constraint on a node label or relationship type.
    AddConstraint {
        /// Node or relationship.
        entity: EntityKind,
        /// Target label or relationship type.
        label_or_type: String,
        /// Constrained properties.
        properties: Vec<String>,
        /// Constraint kind (`unique`, `exists`, `key`, `type`).
        constraint_kind: ConstraintKind,
        /// Property type for `ConstraintKind::Type`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        property_type: Option<String>,
        /// Optional explicit constraint name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// Drop a constraint on a node label or relationship type.
    DropConstraint {
        /// Node or relationship.
        entity: EntityKind,
        /// Target label or relationship type.
        label_or_type: String,
        /// Constrained properties.
        properties: Vec<String>,
        /// Constraint kind (`unique`, `exists`, `key`, `type`).
        constraint_kind: ConstraintKind,
        /// Optional explicit constraint name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// Add a secondary index on a node label or relationship type.
    AddIndex {
        /// Node or relationship.
        entity: EntityKind,
        /// Indexed labels or relationship types.
        labels_or_types: Vec<String>,
        /// Indexed properties.
        properties: Vec<String>,
        /// Index kind (`BTREE`, `TEXT`, `POINT`, `VECTOR`, `FULLTEXT`).
        #[serde(default = "default_btree_index_type")]
        index_type: String,
        /// Optional explicit index name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Optional engine-specific options (e.g. vector dimensions/similarity, analyzer).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        options: Option<Value>,
    },
    /// Drop a secondary index on a node label or relationship type.
    DropIndex {
        /// Node or relationship.
        entity: EntityKind,
        /// Indexed labels or relationship types.
        labels_or_types: Vec<String>,
        /// Indexed properties.
        properties: Vec<String>,
        /// Index kind (`BTREE`, `TEXT`, `POINT`, `VECTOR`, `FULLTEXT`).
        #[serde(default = "default_btree_index_type")]
        index_type: String,
        /// Optional explicit index name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// Opt-in raw Cypher or SQL statements inline in the revision.
    Raw {
        /// Optional dialect filter (`cypher`, `memgraph`, `falkordb`, `sql`, `age`, or `None` for any).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dialect: Option<String>,
        /// Single statement string.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        statement: Option<String>,
        /// Multiple statement strings.
        #[serde(default)]
        statements: Vec<String>,
        /// Per-dialect statement lists (`cypher`, `memgraph`, `falkordb`, `postgres_pgq`, `duck_pgq`, `age`).
        #[serde(default)]
        statements_by_dialect: BTreeMap<String, Vec<String>>,
        /// Optional explicit safety annotation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        safety: Option<StepSafety>,
    },
    /// Opt-in raw `.cypher` or `.sql` file relative to the migrations directory.
    RawFile {
        /// Optional dialect filter (`cypher`, `memgraph`, `falkordb`, `sql`, `age`, or `None` for any).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        dialect: Option<String>,
        /// Relative path inside the migrations directory.
        path: String,
        /// Optional explicit safety annotation.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        safety: Option<StepSafety>,
    },
}

fn default_btree_index_type() -> String {
    "BTREE".to_string()
}

/// On-disk migration revision definition.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct MigrationRevision {
    /// Migration file format version (must be `1`).
    #[serde(default = "default_migration_version")]
    pub schema_version: u32,
    /// Unique revision identifier (e.g. `"0001_initial"`).
    pub id: String,
    /// Parent revision id (`None` for the root revision).
    #[serde(default)]
    pub parent: Option<String>,
    /// Optional human-readable description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Ordered forward steps.
    #[serde(default)]
    pub upgrade: Vec<MigrationStep>,
    /// Ordered rollback steps.
    #[serde(default)]
    pub downgrade: Vec<MigrationStep>,
}

impl MigrationRevision {
    /// Creates an empty migration revision with `schema_version = MIGRATION_SCHEMA_VERSION`.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            schema_version: MIGRATION_SCHEMA_VERSION,
            id: id.into(),
            parent: None,
            description: None,
            upgrade: Vec::new(),
            downgrade: Vec::new(),
        }
    }

    /// Overrides the migration schema version.
    pub fn with_schema_version(mut self, schema_version: u32) -> Self {
        self.schema_version = schema_version;
        self
    }

    /// Sets the parent revision identifier.
    pub fn with_parent(mut self, parent: Option<String>) -> Self {
        self.parent = parent;
        self
    }

    /// Sets the optional human-readable description.
    pub fn with_description(mut self, description: Option<String>) -> Self {
        self.description = description;
        self
    }

    /// Sets the ordered forward migration steps.
    pub fn with_upgrade(mut self, upgrade: Vec<MigrationStep>) -> Self {
        self.upgrade = upgrade;
        self
    }

    /// Sets the ordered rollback migration steps.
    pub fn with_downgrade(mut self, downgrade: Vec<MigrationStep>) -> Self {
        self.downgrade = downgrade;
        self
    }
}

/// A revision loaded from disk together with its resolved raw files and SHA-256 checksum.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct LoadedRevision {
    /// Parsed revision definition.
    pub revision: MigrationRevision,
    /// SHA-256 digest (`sha256:<hex>`) covering the revision file and any referenced raw files.
    pub checksum: String,
    /// Primary source path on disk.
    pub source_path: PathBuf,
    /// Resolved contents for any `RawFile` steps keyed by relative path.
    pub raw_files: BTreeMap<String, String>,
}

impl LoadedRevision {
    /// Creates a loaded revision record with an empty `raw_files` map.
    pub fn new(
        revision: MigrationRevision,
        checksum: impl Into<String>,
        source_path: impl Into<PathBuf>,
    ) -> Self {
        Self {
            revision,
            checksum: checksum.into(),
            source_path: source_path.into(),
            raw_files: BTreeMap::new(),
        }
    }

    /// Attaches resolved `RawFile` contents keyed by relative path.
    pub fn with_raw_files(mut self, raw_files: BTreeMap<String, String>) -> Self {
        self.raw_files = raw_files;
        self
    }
}

/// Ordered linear chain of revisions from root to head.
#[derive(Debug, Clone, PartialEq)]
pub struct MigrationChain {
    /// Revisions ordered from root (`parent == None`) to head.
    pub revisions: Vec<LoadedRevision>,
}

impl MigrationChain {
    /// Returns the index of `revision_id` if present.
    pub fn index_of(&self, revision_id: &str) -> Option<usize> {
        self.revisions
            .iter()
            .position(|r| r.revision.id == revision_id)
    }

    /// Returns a revision by id.
    pub fn get(&self, revision_id: &str) -> Option<&LoadedRevision> {
        self.revisions.iter().find(|r| r.revision.id == revision_id)
    }

    /// Returns the head (latest) revision if non-empty.
    pub fn head(&self) -> Option<&LoadedRevision> {
        self.revisions.last()
    }

    /// Returns a map of `revision_id -> checksum`.
    pub fn checksum_map(&self) -> BTreeMap<String, String> {
        self.revisions
            .iter()
            .map(|r| (r.revision.id.clone(), r.checksum.clone()))
            .collect()
    }
}

/// Severity of a migration lint finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LintSeverity {
    /// Advisory warning.
    Warning,
    /// Fatal validation/lint error.
    Error,
}

/// Single finding emitted by `migrate lint` / `validate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LintIssue {
    /// Severity (`warning` or `error`).
    pub severity: LintSeverity,
    /// Related revision id, if applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision_id: Option<String>,
    /// Machine-readable issue code.
    pub code: String,
    /// Human-readable message.
    pub message: String,
}

/// Summary report returned by `lint_migrations`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct LintReport {
    /// `true` when zero errors (and, under strict mode, zero warnings) were found.
    pub valid: bool,
    /// Ordered revision ids discovered.
    pub revision_ids: Vec<String>,
    /// Head revision id, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    /// Whether `voyager.sum` was present and verified.
    pub checksum_manifest_present: bool,
    /// All lint findings.
    pub issues: Vec<LintIssue>,
}

/// Structured drift report comparing declared models against an observed database schema.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct DriftReport {
    /// Engine profile used for capability-aware diffing.
    #[serde(rename = "engine_target")]
    pub engine: EngineTarget,
    /// `true` when additive or destructive schema drift exists.
    pub has_drift: bool,
    /// Full capability-aware `SchemaDiff`.
    pub diff: SchemaDiff,
    /// Constraints present in declared schema and missing on the live database.
    pub missing_constraints: Vec<SchemaChange>,
    /// Constraints present on the live database and absent from declared schema.
    pub extra_constraints: Vec<SchemaChange>,
    /// Constraints whose definition differs between declared and live schemas.
    pub changed_constraints: Vec<SchemaChange>,
    /// Indexes present in declared schema and missing on the live database.
    pub missing_indexes: Vec<SchemaChange>,
    /// Indexes present on the live database and absent from declared schema.
    pub extra_indexes: Vec<SchemaChange>,
    /// Indexes whose options differ between declared and live schemas.
    pub changed_indexes: Vec<SchemaChange>,
    /// Other node/relationship/property/endpoint changes.
    pub other_changes: Vec<SchemaChange>,
    /// Constructs unsupported by the target engine.
    pub unsupported: Vec<SchemaChange>,
    /// Sampled or untyped facts that cannot be verified with certainty.
    pub unverifiable: Vec<SchemaChange>,
}

impl DriftReport {
    /// Builds a [`DriftReport`] from declared and observed [`SchemaDocument`]s,
    /// filtering out internal migration bookkeeping entities and optional label prefixes.
    pub fn from_documents(
        declared: &SchemaDocument,
        observed: &SchemaDocument,
        engine: EngineTarget,
        label_prefix: Option<&str>,
    ) -> Self {
        let decl_filtered = filter_schema_document(declared, label_prefix);
        let obs_filtered = filter_schema_document(observed, label_prefix);
        let diff = SchemaDiff::diff(&decl_filtered, &obs_filtered, engine);

        let mut missing_constraints = Vec::new();
        let mut extra_constraints = Vec::new();
        let mut changed_constraints = Vec::new();
        let mut missing_indexes = Vec::new();
        let mut extra_indexes = Vec::new();
        let mut changed_indexes = Vec::new();
        let mut other_changes = Vec::new();
        let mut unsupported = Vec::new();
        let mut unverifiable = Vec::new();

        for change in &diff.changes {
            match change.severity {
                DiffSeverity::UnsupportedByEngine => unsupported.push(change.clone()),
                DiffSeverity::Unverifiable => unverifiable.push(change.clone()),
                DiffSeverity::Additive | DiffSeverity::Destructive => match change.kind {
                    DiffChangeKind::AddConstraint => missing_constraints.push(change.clone()),
                    DiffChangeKind::DropConstraint => extra_constraints.push(change.clone()),
                    DiffChangeKind::AlterConstraintType => changed_constraints.push(change.clone()),
                    DiffChangeKind::AddIndex => missing_indexes.push(change.clone()),
                    DiffChangeKind::DropIndex => extra_indexes.push(change.clone()),
                    DiffChangeKind::AlterIndexOptions => changed_indexes.push(change.clone()),
                    _ => other_changes.push(change.clone()),
                },
            }
        }

        let has_drift = diff.changes.iter().any(|c| {
            matches!(
                c.severity,
                DiffSeverity::Additive | DiffSeverity::Destructive
            )
        });

        Self {
            engine,
            has_drift,
            diff,
            missing_constraints,
            extra_constraints,
            changed_constraints,
            missing_indexes,
            extra_indexes,
            changed_indexes,
            other_changes,
            unsupported,
            unverifiable,
        }
    }
}

/// Strips internal migration bookkeeping entities and optionally scopes to `label_prefix`.
pub fn filter_schema_document(doc: &SchemaDocument, label_prefix: Option<&str>) -> SchemaDocument {
    let keep_name = |name: &str| -> bool {
        if is_internal_migration_entity(name) {
            return false;
        }
        match label_prefix {
            Some(prefix) => name.starts_with(prefix),
            None => true,
        }
    };

    let mut filtered = doc.clone();
    filtered.nodes.retain(|n| {
        let primary = n.labels.first().map(String::as_str).unwrap_or(&n.name);
        !is_internal_migration_entity(primary)
            && !is_internal_migration_entity(&n.name)
            && label_prefix
                .is_none_or(|p| n.labels.iter().any(|l| l.starts_with(p)) || n.name.starts_with(p))
    });
    filtered
        .relationships
        .retain(|r| keep_name(&r.type_name) || keep_name(&r.name));
    filtered.constraints.retain(|c| keep_name(&c.label_or_type));
    filtered.indexes.retain(|i| {
        if i.labels_or_types.is_empty() {
            label_prefix.is_none()
        } else {
            i.labels_or_types.iter().any(|l| keep_name(l))
        }
    });
    filtered
}
