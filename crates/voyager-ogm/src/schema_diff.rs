//! Capability-aware schema diffing and per-engine [`EngineCapabilities`] /
//! type-equivalence classes.
//!
#![cfg_attr(
    feature = "serde",
    doc = "Compares a declared [`SchemaDocument`] against an observed [`SchemaDocument`] and"
)]
#![cfg_attr(
    not(feature = "serde"),
    doc = "With the `serde` feature, compares a declared schema document against an observed one and"
)]
//! classifies each difference as `Additive`, `Destructive`, `UnsupportedByEngine`,
//! or `Unverifiable`. Facts with `confidence = "sampled"` never produce
//! `Destructive` changes.

#[cfg(feature = "serde")]
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};
#[cfg(feature = "serde")]
use serde_json::Value;

use crate::error::{Error, Result};
use crate::schema::FieldType;
#[cfg(feature = "serde")]
use crate::schema::VectorSimilarity;
#[cfg(feature = "serde")]
use crate::schema_ir::{
    Confidence, ConstraintEntry, ConstraintKind, EntityKind, IndexEntry, NodeEntry, PropertyEntry,
    RelationshipEntry, SchemaDocument,
};

/// Target database engine profile for capability checking and schema diffing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[non_exhaustive]
pub enum EngineTarget {
    /// PostgreSQL SQL/PGQ engine profile (experimental; no released PostgreSQL version has SQL/PGQ; tested against a PostgreSQL 19 Beta 1-3 build).
    #[cfg_attr(
        feature = "serde",
        serde(
            rename = "postgres_pgq",
            alias = "postgres19",
            alias = "postgresql19",
            alias = "pg19",
            alias = "postgres",
            alias = "postgresql",
            alias = "sql",
            alias = "sql_pgq",
            alias = "pgq"
        )
    )]
    PostgresPgq,
    /// DuckDB with DuckPGQ.
    #[cfg_attr(
        feature = "serde",
        serde(rename = "duck_pgq", alias = "duckpgq", alias = "duckdb")
    )]
    DuckPgq,
    /// PostgreSQL with Apache AGE.
    Age,
    /// Neo4j Community Edition.
    Neo4jCommunity,
    /// Neo4j Enterprise Edition.
    Neo4jEnterprise,
    /// Memgraph.
    Memgraph,
    /// FalkorDB.
    #[cfg_attr(feature = "serde", serde(rename = "falkordb", alias = "falkor_db"))]
    FalkorDb,
}

impl EngineTarget {
    /// Canonical lowercase identifier for this engine profile.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::PostgresPgq => "postgres_pgq",
            Self::DuckPgq => "duck_pgq",
            Self::Age => "age",
            Self::Neo4jCommunity => "neo4j_community",
            Self::Neo4jEnterprise => "neo4j_enterprise",
            Self::Memgraph => "memgraph",
            Self::FalkorDb => "falkordb",
        }
    }

    /// Whether this engine uses a Cypher-family query language (Neo4j, Memgraph, FalkorDB).
    pub fn is_cypher_family(self) -> bool {
        match self {
            Self::Neo4jCommunity | Self::Neo4jEnterprise | Self::Memgraph | Self::FalkorDb => true,
            Self::PostgresPgq | Self::DuckPgq | Self::Age => false,
        }
    }

    /// Parses an engine name and optional server edition (e.g. `"neo4j"` + `"enterprise"`).
    pub fn parse(engine: &str, edition: Option<&str>) -> Result<Self> {
        let norm = engine.trim().to_ascii_lowercase();
        let ed = edition.map(|e| e.trim().to_ascii_lowercase());
        match norm.as_str() {
            "postgres_pgq" | "postgres" | "postgresql" | "pg19" | "postgres19"
            | "postgresql19" | "sql" | "sql_pgq" | "pgq" => Ok(Self::PostgresPgq),
            "duck_pgq" | "duckpgq" | "duckdb" => Ok(Self::DuckPgq),
            "age" | "apache_age" | "postgres_age" => Ok(Self::Age),
            "neo4j" | "cypher" | "cypher_25" | "opencypher" => match ed.as_deref() {
                Some("enterprise") => Ok(Self::Neo4jEnterprise),
                _ => Ok(Self::Neo4jCommunity),
            },
            "neo4j_community" | "neo4j-community" => Ok(Self::Neo4jCommunity),
            "neo4j_enterprise" | "neo4j-enterprise" => Ok(Self::Neo4jEnterprise),
            "memgraph" => Ok(Self::Memgraph),
            "falkordb" | "falkor" => Ok(Self::FalkorDb),
            _ => Err(Error::UnsupportedDialect {
                dialect: engine.to_string(),
                feature: "schema capabilities and diffing (supported: postgres_pgq, duck_pgq, age, neo4j_community, neo4j_enterprise, memgraph, falkordb)".to_string(),
            }),
        }
    }

    /// Returns the static capability matrix for this engine profile.
    pub fn capabilities(&self) -> EngineCapabilities {
        EngineCapabilities::for_engine(*self)
    }
}

impl fmt::Display for EngineTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for EngineTarget {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s, None)
    }
}

/// Canonical per-engine type equivalence class.
#[cfg_attr(
    feature = "serde",
    doc = "Used when comparing types in [`SchemaDiff`]."
)]
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum TypeEquivalenceClass {
    /// Textual string family (`STRING`, `TEXT`, `VARCHAR`, `UUID`, ...).
    String,
    /// Integer family (`INTEGER`, `BIGINT`, `INT4`, `SMALLINT`, ...).
    Int64,
    /// Floating-point / numeric family (`FLOAT`, `DOUBLE PRECISION`, `REAL`, ...).
    Float64,
    /// Boolean family (`BOOLEAN`, `BOOL`).
    Boolean,
    /// Calendar date family (`DATE`).
    Date,
    /// Time-of-day family (`TIME`, `TIMETZ`, `LOCAL TIME`, `ZONED TIME`, ...).
    Time,
    /// Timestamp family (`DATETIME`, `TIMESTAMPTZ`, `ZONED DATETIME`, `LOCAL DATETIME`, ...).
    DateTime,
    /// Duration / interval family (`DURATION`, `INTERVAL`).
    Duration,
    /// Raw bytes family (`BYTES`, `BYTEA`, `BLOB`, `BYTEARRAY`).
    Bytes,
    /// Spatial point family (`POINT`).
    Point,
    /// Key-value map / JSON document family (`MAP`, `JSON`, `JSONB`).
    Map,
    /// Homogeneous list/array family.
    List(Box<TypeEquivalenceClass>),
    /// Unconstrained dynamic type (`ANY`).
    Any,
    /// Unmapped vendor-specific type.
    Custom(String),
}

/// Per-engine DDL, introspection, constraint, index, and type capabilities.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct EngineCapabilities {
    /// Target engine profile.
    pub target: EngineTarget,
    /// Whether the engine exposes an authoritative catalog for live introspection.
    pub supports_catalog_introspection: bool,
    /// Whether a single vertex element can carry multiple labels declaratively.
    pub supports_multi_label_nodes: bool,
    /// Whether relationship endpoints are enforced by the schema catalog.
    pub enforces_relationship_endpoints: bool,
    /// Node `UNIQUE` constraint support.
    pub node_unique: bool,
    /// Node `EXISTS` (`NOT NULL`) constraint support.
    pub node_exists: bool,
    /// Node `KEY` (`NODE_KEY` / `PRIMARY KEY`) constraint support.
    pub node_key: bool,
    /// Node property `TYPE` constraint support.
    pub node_type: bool,
    /// Relationship `UNIQUE` constraint support.
    pub rel_unique: bool,
    /// Relationship `EXISTS` (`NOT NULL`) constraint support.
    pub rel_exists: bool,
    /// Relationship `KEY` (`RELATIONSHIP_KEY` / `PRIMARY KEY`) constraint support.
    pub rel_key: bool,
    /// Relationship property `TYPE` constraint support.
    pub rel_type: bool,
    /// Node B-Tree / Range index support.
    pub node_btree_index: bool,
    /// Node substring `TEXT` index support.
    pub node_text_index: bool,
    /// Node spatial `POINT` index support.
    pub node_point_index: bool,
    /// Node ANN `VECTOR` index support.
    pub node_vector_index: bool,
    /// Node `FULLTEXT` index support.
    pub node_fulltext_index: bool,
    /// Relationship B-Tree / Range index support.
    pub rel_btree_index: bool,
    /// Relationship substring `TEXT` index support.
    pub rel_text_index: bool,
    /// Relationship spatial `POINT` index support.
    pub rel_point_index: bool,
    /// Relationship ANN `VECTOR` index support.
    pub rel_vector_index: bool,
    /// Relationship `FULLTEXT` index support.
    pub rel_fulltext_index: bool,
    /// Whether `FieldType::Bytes` is supported as a stored property.
    pub supports_bytes_property: bool,
    /// Whether `FieldType::Point` is supported as a stored property.
    pub supports_point_property: bool,
    /// Whether `FieldType::Time` is supported as a stored property.
    pub supports_time_property: bool,
    /// Whether `FieldType::Date` is supported as a stored property.
    pub supports_date_property: bool,
    /// Whether `FieldType::DateTime` is supported as a stored property.
    pub supports_datetime_property: bool,
    /// Whether `FieldType::Duration` is supported as a stored property.
    pub supports_duration_property: bool,
    /// Whether `FieldType::Map` is supported as a stored property.
    pub supports_map_property: bool,
    /// Whether nested lists (`List<List<_>>`) are supported as stored properties.
    pub supports_nested_list_property: bool,
    /// Whether `List<T>` retains element type information in catalog/introspection.
    pub tracks_list_element_type: bool,
}

impl EngineCapabilities {
    /// Returns the capability profile for `target`.
    pub fn for_engine(target: EngineTarget) -> Self {
        match target {
            EngineTarget::PostgresPgq => Self {
                target,
                supports_catalog_introspection: true,
                supports_multi_label_nodes: true,
                enforces_relationship_endpoints: true,
                node_unique: true,
                node_exists: true,
                node_key: true,
                node_type: true,
                rel_unique: true,
                rel_exists: true,
                rel_key: true,
                rel_type: true,
                node_btree_index: true,
                node_text_index: false,
                node_point_index: false,
                node_vector_index: true,
                node_fulltext_index: true,
                rel_btree_index: true,
                rel_text_index: false,
                rel_point_index: false,
                rel_vector_index: true,
                rel_fulltext_index: true,
                supports_bytes_property: true,
                supports_point_property: true,
                supports_time_property: true,
                supports_date_property: true,
                supports_datetime_property: true,
                supports_duration_property: true,
                supports_map_property: true,
                supports_nested_list_property: true,
                tracks_list_element_type: true,
            },
            EngineTarget::DuckPgq => Self {
                target,
                supports_catalog_introspection: false,
                supports_multi_label_nodes: false,
                enforces_relationship_endpoints: true,
                node_unique: true,
                node_exists: true,
                node_key: true,
                node_type: true,
                rel_unique: true,
                rel_exists: true,
                rel_key: true,
                rel_type: true,
                node_btree_index: true,
                node_text_index: false,
                node_point_index: false,
                node_vector_index: true,
                node_fulltext_index: true,
                rel_btree_index: true,
                rel_text_index: false,
                rel_point_index: false,
                rel_vector_index: true,
                rel_fulltext_index: true,
                supports_bytes_property: true,
                supports_point_property: false,
                supports_time_property: true,
                supports_date_property: true,
                supports_datetime_property: true,
                supports_duration_property: true,
                supports_map_property: true,
                supports_nested_list_property: true,
                tracks_list_element_type: true,
            },
            EngineTarget::Age => Self {
                target,
                supports_catalog_introspection: false,
                supports_multi_label_nodes: false,
                enforces_relationship_endpoints: false,
                node_unique: false,
                node_exists: false,
                node_key: false,
                node_type: false,
                rel_unique: false,
                rel_exists: false,
                rel_key: false,
                rel_type: false,
                node_btree_index: false,
                node_text_index: false,
                node_point_index: false,
                node_vector_index: true,
                node_fulltext_index: true,
                rel_btree_index: false,
                rel_text_index: false,
                rel_point_index: false,
                rel_vector_index: false,
                rel_fulltext_index: false,
                supports_bytes_property: false,
                supports_point_property: false,
                supports_time_property: false,
                supports_date_property: false,
                supports_datetime_property: false,
                supports_duration_property: false,
                supports_map_property: true,
                supports_nested_list_property: true,
                tracks_list_element_type: false,
            },
            EngineTarget::Neo4jCommunity => Self {
                target,
                supports_catalog_introspection: true,
                supports_multi_label_nodes: true,
                enforces_relationship_endpoints: false,
                node_unique: true,
                node_exists: false,
                node_key: false,
                node_type: false,
                rel_unique: false,
                rel_exists: false,
                rel_key: false,
                rel_type: false,
                node_btree_index: true,
                node_text_index: true,
                node_point_index: true,
                node_vector_index: true,
                node_fulltext_index: true,
                rel_btree_index: true,
                rel_text_index: true,
                rel_point_index: true,
                rel_vector_index: true,
                rel_fulltext_index: true,
                supports_bytes_property: true,
                supports_point_property: true,
                supports_time_property: true,
                supports_date_property: true,
                supports_datetime_property: true,
                supports_duration_property: true,
                supports_map_property: false,
                supports_nested_list_property: false,
                tracks_list_element_type: true,
            },
            EngineTarget::Neo4jEnterprise => Self {
                target,
                supports_catalog_introspection: true,
                supports_multi_label_nodes: true,
                enforces_relationship_endpoints: false,
                node_unique: true,
                node_exists: true,
                node_key: true,
                node_type: true,
                rel_unique: true,
                rel_exists: true,
                rel_key: true,
                rel_type: true,
                node_btree_index: true,
                node_text_index: true,
                node_point_index: true,
                node_vector_index: true,
                node_fulltext_index: true,
                rel_btree_index: true,
                rel_text_index: true,
                rel_point_index: true,
                rel_vector_index: true,
                rel_fulltext_index: true,
                supports_bytes_property: true,
                supports_point_property: true,
                supports_time_property: true,
                supports_date_property: true,
                supports_datetime_property: true,
                supports_duration_property: true,
                supports_map_property: false,
                supports_nested_list_property: false,
                tracks_list_element_type: true,
            },
            EngineTarget::Memgraph => Self {
                target,
                supports_catalog_introspection: true,
                supports_multi_label_nodes: true,
                enforces_relationship_endpoints: false,
                node_unique: true,
                node_exists: true,
                node_key: false,
                node_type: true,
                rel_unique: false,
                rel_exists: false,
                rel_key: false,
                rel_type: false,
                node_btree_index: true,
                node_text_index: true,
                node_point_index: true,
                node_vector_index: true,
                node_fulltext_index: true,
                rel_btree_index: true,
                rel_text_index: true,
                rel_point_index: false,
                rel_vector_index: false,
                rel_fulltext_index: true,
                supports_bytes_property: false,
                supports_point_property: true,
                supports_time_property: true,
                supports_date_property: true,
                supports_datetime_property: true,
                supports_duration_property: true,
                supports_map_property: true,
                supports_nested_list_property: true,
                tracks_list_element_type: false,
            },
            EngineTarget::FalkorDb => Self {
                target,
                supports_catalog_introspection: true,
                supports_multi_label_nodes: true,
                enforces_relationship_endpoints: false,
                node_unique: true,
                node_exists: true,
                node_key: false,
                node_type: false,
                rel_unique: true,
                rel_exists: true,
                rel_key: false,
                rel_type: false,
                node_btree_index: true,
                node_text_index: false,
                node_point_index: false,
                node_vector_index: true,
                node_fulltext_index: true,
                rel_btree_index: true,
                rel_text_index: false,
                rel_point_index: false,
                rel_vector_index: true,
                rel_fulltext_index: true,
                supports_bytes_property: false,
                supports_point_property: false,
                supports_time_property: true,
                supports_date_property: true,
                supports_datetime_property: true,
                supports_duration_property: true,
                supports_map_property: false,
                supports_nested_list_property: true,
                tracks_list_element_type: false,
            },
        }
    }

    /// Maps a [`FieldType`] to its [`TypeEquivalenceClass`] for this engine.
    pub fn type_class(&self, ft: &FieldType) -> TypeEquivalenceClass {
        match ft {
            FieldType::String => TypeEquivalenceClass::String,
            FieldType::Int64 => TypeEquivalenceClass::Int64,
            FieldType::Float64 => TypeEquivalenceClass::Float64,
            FieldType::Boolean => TypeEquivalenceClass::Boolean,
            FieldType::Date => TypeEquivalenceClass::Date,
            FieldType::Time => TypeEquivalenceClass::Time,
            FieldType::DateTime => TypeEquivalenceClass::DateTime,
            FieldType::Duration => TypeEquivalenceClass::Duration,
            FieldType::Bytes => TypeEquivalenceClass::Bytes,
            FieldType::Point => TypeEquivalenceClass::Point,
            FieldType::Map => TypeEquivalenceClass::Map,
            FieldType::Any => match self.target {
                EngineTarget::PostgresPgq | EngineTarget::DuckPgq => TypeEquivalenceClass::String,
                _ => TypeEquivalenceClass::Any,
            },
            FieldType::List(inner) => {
                if !self.tracks_list_element_type {
                    TypeEquivalenceClass::List(Box::new(TypeEquivalenceClass::Any))
                } else {
                    TypeEquivalenceClass::List(Box::new(self.type_class(inner)))
                }
            }
            FieldType::Custom(raw) => self.custom_type_class(raw),
        }
    }

    fn custom_type_class(&self, raw: &str) -> TypeEquivalenceClass {
        let upper = raw.trim().to_ascii_uppercase();
        if let Some(elem) = upper.strip_suffix("[]") {
            return self.type_class(&FieldType::List(Box::new(FieldType::parse_str(elem))));
        }
        match upper.as_str() {
            "STR" | "STRING" | "TEXT" | "VARCHAR" | "CHARACTER VARYING" | "CHAR" | "CHARACTER"
            | "NAME" | "CITEXT" | "UUID" => TypeEquivalenceClass::String,
            "INT" | "INT2" | "INT4" | "INT8" | "INT64" | "INTEGER" | "BIGINT" | "SMALLINT"
            | "HUGEINT" | "SERIAL" | "BIGSERIAL" => TypeEquivalenceClass::Int64,
            "FLOAT" | "FLOAT4" | "FLOAT8" | "FLOAT64" | "DOUBLE" | "DOUBLE PRECISION" | "REAL"
            | "NUMERIC" | "DECIMAL" => TypeEquivalenceClass::Float64,
            "BOOL" | "BOOLEAN" => TypeEquivalenceClass::Boolean,
            "DATE" => TypeEquivalenceClass::Date,
            "TIME"
            | "TIMETZ"
            | "LOCAL TIME"
            | "ZONED TIME"
            | "LOCALTIME"
            | "ZONEDTIME"
            | "TIME WITHOUT TIME ZONE"
            | "TIME WITH TIME ZONE" => TypeEquivalenceClass::Time,
            "DATETIME"
            | "TIMESTAMP"
            | "TIMESTAMPTZ"
            | "ZONED DATETIME"
            | "LOCAL DATETIME"
            | "ZONEDDATETIME"
            | "LOCALDATETIME"
            | "TIMESTAMP WITH TIME ZONE"
            | "TIMESTAMP WITHOUT TIME ZONE" => TypeEquivalenceClass::DateTime,
            "DURATION" | "INTERVAL" => TypeEquivalenceClass::Duration,
            "BYTES" | "BYTEA" | "BLOB" | "BYTEARRAY" => TypeEquivalenceClass::Bytes,
            "POINT" => TypeEquivalenceClass::Point,
            "MAP" | "DICT" | "OBJECT" | "JSON" | "JSONB" => TypeEquivalenceClass::Map,
            "VECTOR"
                if matches!(
                    self.target,
                    EngineTarget::PostgresPgq | EngineTarget::DuckPgq
                ) =>
            {
                TypeEquivalenceClass::List(Box::new(TypeEquivalenceClass::Float64))
            }
            "ANY" | "PROPERTYVALUE" => self.type_class(&FieldType::Any),
            _ => TypeEquivalenceClass::Custom(upper),
        }
    }

    /// Returns `true` if `a` and `b` belong to the same type equivalence class on this engine.
    pub fn types_equivalent(&self, a: &FieldType, b: &FieldType) -> bool {
        let ca = self.type_class(a);
        let cb = self.type_class(b);
        if ca == cb {
            return true;
        }
        // On SQL engines `List(Any)` maps to `TEXT[]`, which matches `List(String)`.
        if matches!(
            self.target,
            EngineTarget::PostgresPgq | EngineTarget::DuckPgq
        ) && matches!(
            (&ca, &cb),
            (TypeEquivalenceClass::List(x), TypeEquivalenceClass::List(y))
                if matches!(x.as_ref(), TypeEquivalenceClass::String | TypeEquivalenceClass::Any)
                    && matches!(y.as_ref(), TypeEquivalenceClass::String | TypeEquivalenceClass::Any)
        ) {
            return true;
        }
        false
    }

    /// Returns `true` if `ft` is supported as a stored property type on this engine.
    pub fn supports_field_type(&self, ft: &FieldType) -> bool {
        match ft {
            FieldType::Bytes => self.supports_bytes_property,
            FieldType::Point => self.supports_point_property,
            FieldType::Time => self.supports_time_property,
            FieldType::Date => self.supports_date_property,
            FieldType::DateTime => self.supports_datetime_property,
            FieldType::Duration => self.supports_duration_property,
            FieldType::Map => self.supports_map_property,
            FieldType::List(inner) => {
                if matches!(inner.as_ref(), FieldType::List(_))
                    && !self.supports_nested_list_property
                {
                    return false;
                }
                if matches!(inner.as_ref(), FieldType::Map) && !self.supports_map_property {
                    return false;
                }
                self.supports_field_type(inner)
            }
            FieldType::Custom(raw) => match self.custom_type_class(raw) {
                TypeEquivalenceClass::Bytes => self.supports_bytes_property,
                TypeEquivalenceClass::Point => self.supports_point_property,
                TypeEquivalenceClass::Time => self.supports_time_property,
                TypeEquivalenceClass::Date => self.supports_date_property,
                TypeEquivalenceClass::DateTime => self.supports_datetime_property,
                TypeEquivalenceClass::Duration => self.supports_duration_property,
                TypeEquivalenceClass::Map => self.supports_map_property,
                _ => true,
            },
            _ => true,
        }
    }

    /// Returns `true` if this engine supports `UNIQUE` constraints on `entity`.
    #[cfg(feature = "serde")]
    #[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
    pub fn supports_unique(&self, entity: EntityKind) -> bool {
        match entity {
            EntityKind::Node => self.node_unique,
            EntityKind::Relationship => self.rel_unique,
        }
    }

    /// Returns `true` if this engine supports `EXISTS` (`NOT NULL`) constraints on `entity`.
    #[cfg(feature = "serde")]
    #[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
    pub fn supports_exists(&self, entity: EntityKind) -> bool {
        match entity {
            EntityKind::Node => self.node_exists,
            EntityKind::Relationship => self.rel_exists,
        }
    }

    /// Returns `true` if this engine supports `KEY` constraints on `entity`.
    #[cfg(feature = "serde")]
    #[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
    pub fn supports_key(&self, entity: EntityKind) -> bool {
        match entity {
            EntityKind::Node => self.node_key,
            EntityKind::Relationship => self.rel_key,
        }
    }

    /// Returns `true` if this engine supports property `TYPE` constraints on `entity`.
    #[cfg(feature = "serde")]
    #[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
    pub fn supports_type_constraint(&self, entity: EntityKind) -> bool {
        match entity {
            EntityKind::Node => self.node_type,
            EntityKind::Relationship => self.rel_type,
        }
    }

    /// Returns `true` if this engine supports the given constraint entry.
    #[cfg(feature = "serde")]
    #[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
    pub fn supports_constraint(&self, constraint: &ConstraintEntry) -> bool {
        match constraint.kind {
            ConstraintKind::Unique => self.supports_unique(constraint.entity),
            ConstraintKind::Exists => self.supports_exists(constraint.entity),
            ConstraintKind::Key => self.supports_key(constraint.entity),
            ConstraintKind::Type => {
                if !self.supports_type_constraint(constraint.entity) {
                    return false;
                }
                if matches!(self.target, EngineTarget::Neo4jEnterprise)
                    && let Some(ref pt) = constraint.property_type
                {
                    let parsed = FieldType::parse_str(pt);
                    if matches!(parsed, FieldType::Bytes | FieldType::Map) {
                        return false;
                    }
                }
                true
            }
        }
    }

    /// Returns `true` if this engine supports the given index entry.
    #[cfg(feature = "serde")]
    #[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
    pub fn supports_index(&self, index: &IndexEntry) -> bool {
        let kind = normalize_index_kind(&index.index_type);
        match (index.entity, kind.as_str()) {
            (EntityKind::Node, "BTREE") => self.node_btree_index,
            (EntityKind::Node, "TEXT") => self.node_text_index,
            (EntityKind::Node, "POINT") => self.node_point_index,
            (EntityKind::Node, "VECTOR") => self.node_vector_index,
            (EntityKind::Node, "FULLTEXT") => self.node_fulltext_index,
            (EntityKind::Relationship, "BTREE") => self.rel_btree_index,
            (EntityKind::Relationship, "TEXT") => self.rel_text_index,
            (EntityKind::Relationship, "POINT") => self.rel_point_index,
            (EntityKind::Relationship, "VECTOR") => self.rel_vector_index,
            (EntityKind::Relationship, "FULLTEXT") => self.rel_fulltext_index,
            _ => true,
        }
    }
}

/// Normalizes engine index type names to canonical diff classes.
pub fn normalize_index_kind(raw: &str) -> String {
    match raw.trim().to_ascii_uppercase().as_str() {
        "RANGE" | "BTREE" | "DEFAULT" | "EXACT-MATCH" => "BTREE".to_string(),
        "GIN" => "FULLTEXT".to_string(),
        "HNSW" | "IVFFLAT" => "VECTOR".to_string(),
        other => other.to_string(),
    }
}

/// Classification bucket for a single schema change.
#[cfg_attr(feature = "serde", doc = "See [`SchemaChange`].")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[non_exhaustive]
pub enum DiffSeverity {
    /// Safe addition (new label, property, constraint, index, or endpoint).
    Additive,
    /// Potentially data-losing or breaking change against an authoritative catalog.
    Destructive,
    /// Declared schema construct cannot be represented or enforced by the target engine.
    UnsupportedByEngine,
    /// Change cannot be safely verified (e.g. derived from sampled facts or untyped storage).
    Unverifiable,
}

/// Specific kind of difference detected between declared and observed schemas.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[cfg_attr(feature = "serde", serde(rename_all = "snake_case"))]
#[non_exhaustive]
pub enum DiffChangeKind {
    /// Add a new node label.
    AddNode,
    /// Drop an existing node label.
    DropNode,
    /// Add a new relationship type.
    AddRelationship,
    /// Drop an existing relationship type.
    DropRelationship,
    /// Add a new property to a node or relationship.
    AddProperty,
    /// Drop an existing property from a node or relationship.
    DropProperty,
    /// Property type differs incompatibly between declared and observed schemas.
    AlterPropertyType,
    /// Add a new constraint.
    AddConstraint,
    /// Drop an existing constraint.
    DropConstraint,
    /// Constraint type differs incompatibly.
    AlterConstraintType,
    /// Add a new index.
    AddIndex,
    /// Drop an existing index.
    DropIndex,
    /// Vector or index options changed incompatibly.
    AlterIndexOptions,
    /// Add a relationship endpoint label.
    AddEndpoint,
    /// Drop a relationship endpoint label.
    DropEndpoint,
    /// Declared construct is unsupported by the target engine.
    UnsupportedConstruct,
    /// Fact could not be verified reliably.
    UnverifiableFact,
}

/// A single classified schema difference.
#[cfg(feature = "serde")]
#[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SchemaChange {
    /// Classification bucket (`additive`, `destructive`, `unsupported_by_engine`, `unverifiable`).
    pub severity: DiffSeverity,
    /// Specific change kind.
    pub kind: DiffChangeKind,
    /// Entity kind (`node` or `relationship`), if applicable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity: Option<EntityKind>,
    /// Target identifier (e.g. `"Person"`, `"Person.email"`, `"KNOWS"`).
    pub target: String,
    /// Human-readable explanation of the difference.
    pub message: String,
    /// Optional structured context for downstream tooling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

/// Result of comparing a declared [`SchemaDocument`] against an observed [`SchemaDocument`]
/// under a target engine's [`EngineCapabilities`].
#[cfg(feature = "serde")]
#[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SchemaDiff {
    /// Engine profile whose capabilities drove this diff.
    #[serde(rename = "engine_target")]
    pub engine: EngineTarget,
    /// Ordered list of classified schema changes.
    pub changes: Vec<SchemaChange>,
}

#[cfg(feature = "serde")]
#[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
impl SchemaDiff {
    /// Computes the semantic diff between `declared` and `observed` for `engine`.
    ///
    /// - Constraints and indexes are matched semantically by `(entity, owner,
    ///   properties, kind/type)`, never by generated database name.
    /// - Facts whose effective confidence is `Confidence::Sampled` never produce
    ///   `DiffSeverity::Destructive` changes.
    pub fn diff(
        declared: &SchemaDocument,
        observed: &SchemaDocument,
        engine: EngineTarget,
    ) -> Self {
        let caps = engine.capabilities();
        let mut changes = Vec::new();

        diff_nodes(declared, observed, &caps, &mut changes);
        diff_relationships(declared, observed, &caps, &mut changes);
        diff_constraints(declared, observed, &caps, &mut changes);
        diff_indexes(declared, observed, &caps, &mut changes);

        Self { engine, changes }
    }

    /// Returns `true` when there are no differences.
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }

    /// Returns all changes with a given [`DiffSeverity`].
    pub fn by_severity(&self, severity: DiffSeverity) -> Vec<&SchemaChange> {
        self.changes
            .iter()
            .filter(|c| c.severity == severity)
            .collect()
    }

    /// Returns all `Additive` changes.
    pub fn additive(&self) -> Vec<&SchemaChange> {
        self.by_severity(DiffSeverity::Additive)
    }

    /// Returns all `Destructive` changes.
    pub fn destructive(&self) -> Vec<&SchemaChange> {
        self.by_severity(DiffSeverity::Destructive)
    }

    /// Returns all `UnsupportedByEngine` changes.
    pub fn unsupported_by_engine(&self) -> Vec<&SchemaChange> {
        self.by_severity(DiffSeverity::UnsupportedByEngine)
    }

    /// Returns all `Unverifiable` changes.
    pub fn unverifiable(&self) -> Vec<&SchemaChange> {
        self.by_severity(DiffSeverity::Unverifiable)
    }

    /// Returns `true` if any change is `Destructive`.
    pub fn has_destructive(&self) -> bool {
        self.changes
            .iter()
            .any(|c| c.severity == DiffSeverity::Destructive)
    }

    /// Returns `true` if any change is `UnsupportedByEngine`.
    pub fn has_unsupported(&self) -> bool {
        self.changes
            .iter()
            .any(|c| c.severity == DiffSeverity::UnsupportedByEngine)
    }

    /// Serializes this diff to a JSON string.
    pub fn to_json_string(&self) -> Result<String> {
        serde_json::to_string(self).map_err(|err| Error::SchemaError(err.to_string()))
    }
}

#[cfg(feature = "serde")]
fn classify_removal(confidence: Confidence) -> DiffSeverity {
    match confidence {
        Confidence::Catalog => DiffSeverity::Destructive,
        Confidence::Sampled => DiffSeverity::Unverifiable,
    }
}

#[cfg(feature = "serde")]
fn node_primary_label(node: &NodeEntry) -> &str {
    node.labels
        .first()
        .map(String::as_str)
        .unwrap_or(node.name.as_str())
}

#[cfg(feature = "serde")]
fn diff_nodes(
    declared: &SchemaDocument,
    observed: &SchemaDocument,
    caps: &EngineCapabilities,
    changes: &mut Vec<SchemaChange>,
) {
    let mut obs_by_label: BTreeMap<&str, &NodeEntry> = BTreeMap::new();
    for node in &observed.nodes {
        obs_by_label.insert(node_primary_label(node), node);
    }
    let mut decl_by_label: BTreeMap<&str, &NodeEntry> = BTreeMap::new();
    for node in &declared.nodes {
        decl_by_label.insert(node_primary_label(node), node);
    }

    for (label, decl_node) in &decl_by_label {
        if decl_node.labels.len() > 1 && !caps.supports_multi_label_nodes {
            changes.push(SchemaChange {
                severity: DiffSeverity::UnsupportedByEngine,
                kind: DiffChangeKind::UnsupportedConstruct,
                entity: Some(EntityKind::Node),
                target: (*label).to_string(),
                message: format!(
                    "Engine '{}' does not support multi-label node declarations on '{label}'",
                    caps.target
                ),
                details: None,
            });
        }

        let Some(obs_node) = obs_by_label.get(label) else {
            changes.push(SchemaChange {
                severity: DiffSeverity::Additive,
                kind: DiffChangeKind::AddNode,
                entity: Some(EntityKind::Node),
                target: (*label).to_string(),
                message: format!("Add node label '{label}'"),
                details: None,
            });
            for prop in decl_node.properties.values() {
                if let Some(ft) = prop.resolved_field_type()
                    && !caps.supports_field_type(&ft)
                {
                    changes.push(SchemaChange {
                        severity: DiffSeverity::UnsupportedByEngine,
                        kind: DiffChangeKind::UnsupportedConstruct,
                        entity: Some(EntityKind::Node),
                        target: format!("{label}.{}", prop.name),
                        message: format!(
                            "Engine '{}' does not support property type '{}' on '{label}.{}'",
                            caps.target,
                            ft.canonical_name(),
                            prop.name
                        ),
                        details: None,
                    });
                }
            }
            continue;
        };

        let obs_labels: BTreeSet<&str> = obs_node.labels.iter().map(String::as_str).collect();
        for declared_label in &decl_node.labels {
            if !obs_labels.contains(declared_label.as_str()) {
                changes.push(SchemaChange {
                    severity: DiffSeverity::Additive,
                    kind: DiffChangeKind::AddNode,
                    entity: Some(EntityKind::Node),
                    target: declared_label.clone(),
                    message: format!(
                        "Add node label '{declared_label}' to element mapped by '{label}'"
                    ),
                    details: None,
                });
            }
        }

        diff_properties(
            EntityKind::Node,
            label,
            &decl_node.properties,
            &obs_node.properties,
            obs_node.effective_confidence(observed.confidence),
            caps,
            changes,
        );
    }

    for (label, obs_node) in &obs_by_label {
        if decl_by_label.contains_key(label) {
            continue;
        }
        let conf = obs_node.effective_confidence(observed.confidence);
        let severity = classify_removal(conf);
        let kind = if severity == DiffSeverity::Destructive {
            DiffChangeKind::DropNode
        } else {
            DiffChangeKind::UnverifiableFact
        };
        changes.push(SchemaChange {
            severity,
            kind,
            entity: Some(EntityKind::Node),
            target: (*label).to_string(),
            message: if severity == DiffSeverity::Destructive {
                format!("Drop catalog node label '{label}' not present in declared schema")
            } else {
                format!(
                    "Observed node label '{label}' has sampled confidence and is absent from declared schema"
                )
            },
            details: None,
        });
    }
}

#[cfg(feature = "serde")]
fn diff_relationships(
    declared: &SchemaDocument,
    observed: &SchemaDocument,
    caps: &EngineCapabilities,
    changes: &mut Vec<SchemaChange>,
) {
    let mut obs_by_type: BTreeMap<&str, &RelationshipEntry> = BTreeMap::new();
    for rel in &observed.relationships {
        obs_by_type.insert(rel.type_name.as_str(), rel);
    }
    let mut decl_by_type: BTreeMap<&str, &RelationshipEntry> = BTreeMap::new();
    for rel in &declared.relationships {
        decl_by_type.insert(rel.type_name.as_str(), rel);
    }

    for (rel_type, decl_rel) in &decl_by_type {
        if caps.enforces_relationship_endpoints
            && (decl_rel.source_labels.is_empty() || decl_rel.target_labels.is_empty())
        {
            changes.push(SchemaChange {
                severity: DiffSeverity::UnsupportedByEngine,
                kind: DiffChangeKind::UnsupportedConstruct,
                entity: Some(EntityKind::Relationship),
                target: (*rel_type).to_string(),
                message: format!(
                    "Engine '{}' requires explicit source_labels and target_labels for relationship '{rel_type}'",
                    caps.target
                ),
                details: None,
            });
        }
        if caps.enforces_relationship_endpoints
            && (decl_rel.source_labels.len() > 1 || decl_rel.target_labels.len() > 1)
        {
            changes.push(SchemaChange {
                severity: DiffSeverity::UnsupportedByEngine,
                kind: DiffChangeKind::UnsupportedConstruct,
                entity: Some(EntityKind::Relationship),
                target: (*rel_type).to_string(),
                message: format!(
                    "Engine '{}' cannot map relationship '{rel_type}' with multiple source or target labels to one edge table; split it into one relationship per endpoint pair",
                    caps.target
                ),
                details: None,
            });
        }

        let Some(obs_rel) = obs_by_type.get(rel_type) else {
            changes.push(SchemaChange {
                severity: DiffSeverity::Additive,
                kind: DiffChangeKind::AddRelationship,
                entity: Some(EntityKind::Relationship),
                target: (*rel_type).to_string(),
                message: format!("Add relationship type '{rel_type}'"),
                details: None,
            });
            for prop in decl_rel.properties.values() {
                if let Some(ft) = prop.resolved_field_type()
                    && !caps.supports_field_type(&ft)
                {
                    changes.push(SchemaChange {
                        severity: DiffSeverity::UnsupportedByEngine,
                        kind: DiffChangeKind::UnsupportedConstruct,
                        entity: Some(EntityKind::Relationship),
                        target: format!("{rel_type}.{}", prop.name),
                        message: format!(
                            "Engine '{}' does not support property type '{}' on '{rel_type}.{}'",
                            caps.target,
                            ft.canonical_name(),
                            prop.name
                        ),
                        details: None,
                    });
                }
            }
            continue;
        };

        let obs_conf = obs_rel.effective_confidence(observed.confidence);
        diff_endpoints(rel_type, decl_rel, obs_rel, obs_conf, caps, changes);
        diff_properties(
            EntityKind::Relationship,
            rel_type,
            &decl_rel.properties,
            &obs_rel.properties,
            obs_conf,
            caps,
            changes,
        );
    }

    for (rel_type, obs_rel) in &obs_by_type {
        if decl_by_type.contains_key(rel_type) {
            continue;
        }
        let conf = obs_rel.effective_confidence(observed.confidence);
        let severity = classify_removal(conf);
        let kind = if severity == DiffSeverity::Destructive {
            DiffChangeKind::DropRelationship
        } else {
            DiffChangeKind::UnverifiableFact
        };
        changes.push(SchemaChange {
            severity,
            kind,
            entity: Some(EntityKind::Relationship),
            target: (*rel_type).to_string(),
            message: if severity == DiffSeverity::Destructive {
                format!("Drop catalog relationship type '{rel_type}' not present in declared schema")
            } else {
                format!(
                    "Observed relationship type '{rel_type}' has sampled confidence and is absent from declared schema"
                )
            },
            details: None,
        });
    }
}

#[cfg(feature = "serde")]
fn diff_endpoints(
    rel_type: &str,
    decl_rel: &RelationshipEntry,
    obs_rel: &RelationshipEntry,
    obs_conf: Confidence,
    caps: &EngineCapabilities,
    changes: &mut Vec<SchemaChange>,
) {
    let decl_src: BTreeSet<&str> = decl_rel.source_labels.iter().map(String::as_str).collect();
    let obs_src: BTreeSet<&str> = obs_rel.source_labels.iter().map(String::as_str).collect();
    let decl_tgt: BTreeSet<&str> = decl_rel.target_labels.iter().map(String::as_str).collect();
    let obs_tgt: BTreeSet<&str> = obs_rel.target_labels.iter().map(String::as_str).collect();

    if caps.enforces_relationship_endpoints {
        for s in decl_src.difference(&obs_src) {
            changes.push(SchemaChange {
                severity: DiffSeverity::Additive,
                kind: DiffChangeKind::AddEndpoint,
                entity: Some(EntityKind::Relationship),
                target: rel_type.to_string(),
                message: format!("Add source endpoint label '{s}' on relationship '{rel_type}'"),
                details: None,
            });
        }
        for s in obs_src.difference(&decl_src) {
            let severity = classify_removal(obs_conf);
            changes.push(SchemaChange {
                severity,
                kind: if severity == DiffSeverity::Destructive {
                    DiffChangeKind::DropEndpoint
                } else {
                    DiffChangeKind::UnverifiableFact
                },
                entity: Some(EntityKind::Relationship),
                target: rel_type.to_string(),
                message: format!("Remove source endpoint label '{s}' on relationship '{rel_type}'"),
                details: None,
            });
        }
        for t in decl_tgt.difference(&obs_tgt) {
            changes.push(SchemaChange {
                severity: DiffSeverity::Additive,
                kind: DiffChangeKind::AddEndpoint,
                entity: Some(EntityKind::Relationship),
                target: rel_type.to_string(),
                message: format!("Add target endpoint label '{t}' on relationship '{rel_type}'"),
                details: None,
            });
        }
        for t in obs_tgt.difference(&decl_tgt) {
            let severity = classify_removal(obs_conf);
            changes.push(SchemaChange {
                severity,
                kind: if severity == DiffSeverity::Destructive {
                    DiffChangeKind::DropEndpoint
                } else {
                    DiffChangeKind::UnverifiableFact
                },
                entity: Some(EntityKind::Relationship),
                target: rel_type.to_string(),
                message: format!("Remove target endpoint label '{t}' on relationship '{rel_type}'"),
                details: None,
            });
        }
    } else if decl_src != obs_src || decl_tgt != obs_tgt {
        changes.push(SchemaChange {
            severity: DiffSeverity::Unverifiable,
            kind: DiffChangeKind::UnverifiableFact,
            entity: Some(EntityKind::Relationship),
            target: rel_type.to_string(),
            message: format!(
                "Relationship '{rel_type}' endpoints cannot be verified by catalog on '{}'",
                caps.target
            ),
            details: None,
        });
    }
}

#[cfg(feature = "serde")]
fn diff_properties(
    entity: EntityKind,
    owner: &str,
    decl_props: &BTreeMap<String, PropertyEntry>,
    obs_props: &BTreeMap<String, PropertyEntry>,
    owner_obs_conf: Confidence,
    caps: &EngineCapabilities,
    changes: &mut Vec<SchemaChange>,
) {
    for (name, decl_prop) in decl_props {
        let target = format!("{owner}.{name}");
        let decl_ft = decl_prop.resolved_field_type();
        if let Some(ref ft) = decl_ft
            && !caps.supports_field_type(ft)
        {
            changes.push(SchemaChange {
                severity: DiffSeverity::UnsupportedByEngine,
                kind: DiffChangeKind::UnsupportedConstruct,
                entity: Some(entity),
                target,
                message: format!(
                    "Engine '{}' does not support property type '{}' on '{owner}.{name}'",
                    caps.target,
                    ft.canonical_name()
                ),
                details: None,
            });
            continue;
        }

        let Some(obs_prop) = obs_props.get(name) else {
            changes.push(SchemaChange {
                severity: DiffSeverity::Additive,
                kind: DiffChangeKind::AddProperty,
                entity: Some(entity),
                target,
                message: format!("Add property '{owner}.{name}'"),
                details: None,
            });
            continue;
        };

        let obs_conf = obs_prop.effective_confidence(owner_obs_conf);
        let Some(decl_ft) = decl_ft else {
            continue;
        };
        let Some(obs_ft) = obs_prop.resolved_field_type() else {
            changes.push(SchemaChange {
                severity: DiffSeverity::Unverifiable,
                kind: DiffChangeKind::UnverifiableFact,
                entity: Some(entity),
                target,
                message: format!(
                    "Observed property '{owner}.{name}' has unknown type and cannot be verified"
                ),
                details: None,
            });
            continue;
        };

        // Untyped graph storage (AGE) or mixed sampled values cannot confirm types.
        if !caps.supports_catalog_introspection && matches!(caps.target, EngineTarget::Age) {
            if !caps.types_equivalent(&decl_ft, &obs_ft) {
                changes.push(SchemaChange {
                    severity: DiffSeverity::Unverifiable,
                    kind: DiffChangeKind::UnverifiableFact,
                    entity: Some(entity),
                    target,
                    message: format!(
                        "Property type on '{owner}.{name}' cannot be verified on untyped Apache AGE storage"
                    ),
                    details: None,
                });
            }
            continue;
        }

        if !caps.types_equivalent(&decl_ft, &obs_ft) {
            if obs_conf == Confidence::Sampled {
                changes.push(SchemaChange {
                    severity: DiffSeverity::Unverifiable,
                    kind: DiffChangeKind::UnverifiableFact,
                    entity: Some(entity),
                    target,
                    message: format!(
                        "Sampled type '{}' for '{owner}.{name}' differs from declared '{}' (cannot verify without catalog)",
                        obs_ft.canonical_name(),
                        decl_ft.canonical_name()
                    ),
                    details: None,
                });
            } else {
                changes.push(SchemaChange {
                    severity: DiffSeverity::Destructive,
                    kind: DiffChangeKind::AlterPropertyType,
                    entity: Some(entity),
                    target,
                    message: format!(
                        "Change property '{owner}.{name}' type from '{}' to '{}'",
                        obs_ft.canonical_name(),
                        decl_ft.canonical_name()
                    ),
                    details: None,
                });
            }
        }
    }

    for (name, obs_prop) in obs_props {
        if decl_props.contains_key(name) {
            continue;
        }
        let target = format!("{owner}.{name}");
        let obs_conf = obs_prop.effective_confidence(owner_obs_conf);
        let severity = classify_removal(obs_conf);
        let kind = if severity == DiffSeverity::Destructive {
            DiffChangeKind::DropProperty
        } else {
            DiffChangeKind::UnverifiableFact
        };
        changes.push(SchemaChange {
            severity,
            kind,
            entity: Some(entity),
            target,
            message: if severity == DiffSeverity::Destructive {
                format!("Drop catalog property '{owner}.{name}' not present in declared schema")
            } else {
                format!(
                    "Observed property '{owner}.{name}' has sampled confidence and is absent from declared schema"
                )
            },
            details: None,
        });
    }
}

#[cfg(feature = "serde")]
fn constraint_target(c: &ConstraintEntry) -> String {
    format!("{}({})", c.label_or_type, c.properties.join(", "))
}

#[cfg(feature = "serde")]
fn constraint_semantically_matches(
    a: &ConstraintEntry,
    b: &ConstraintEntry,
    caps: &EngineCapabilities,
) -> bool {
    if a.entity != b.entity
        || a.label_or_type != b.label_or_type
        || a.properties != b.properties
        || a.kind != b.kind
    {
        return false;
    }
    if a.kind == ConstraintKind::Type {
        match (&a.property_type, &b.property_type) {
            (Some(ta), Some(tb)) => {
                caps.types_equivalent(&FieldType::parse_str(ta), &FieldType::parse_str(tb))
            }
            (None, None) => true,
            _ => false,
        }
    } else {
        true
    }
}

#[cfg(feature = "serde")]
fn key_covers(key: &ConstraintEntry, other: &ConstraintEntry) -> bool {
    if key.kind != ConstraintKind::Key
        || key.entity != other.entity
        || key.label_or_type != other.label_or_type
    {
        return false;
    }
    match other.kind {
        ConstraintKind::Unique => key.properties == other.properties,
        ConstraintKind::Exists => {
            other.properties.len() == 1 && key.properties.contains(&other.properties[0])
        }
        _ => false,
    }
}

#[cfg(feature = "serde")]
fn diff_constraints(
    declared: &SchemaDocument,
    observed: &SchemaDocument,
    caps: &EngineCapabilities,
    changes: &mut Vec<SchemaChange>,
) {
    let mut matched_obs = vec![false; observed.constraints.len()];

    for decl in &declared.constraints {
        // Direct semantic match (ignoring database-generated `name` and `engine_type`).
        if let Some((idx, _)) = observed
            .constraints
            .iter()
            .enumerate()
            .find(|(_, obs)| constraint_semantically_matches(decl, obs, caps))
        {
            matched_obs[idx] = true;
            continue;
        }

        // Declared Unique or Exists satisfied by an observed Key constraint.
        if matches!(decl.kind, ConstraintKind::Unique | ConstraintKind::Exists)
            && let Some((idx, _)) = observed
                .constraints
                .iter()
                .enumerate()
                .find(|(_, obs)| key_covers(obs, decl))
        {
            matched_obs[idx] = true;
            continue;
        }

        // Declared Type constraint differing only in property_type from observed Type constraint.
        if decl.kind == ConstraintKind::Type
            && let Some((idx, obs)) = observed.constraints.iter().enumerate().find(|(_, obs)| {
                obs.kind == ConstraintKind::Type
                    && obs.entity == decl.entity
                    && obs.label_or_type == decl.label_or_type
                    && obs.properties == decl.properties
            })
        {
            matched_obs[idx] = true;
            if !caps.supports_constraint(decl) {
                changes.push(SchemaChange {
                    severity: DiffSeverity::UnsupportedByEngine,
                    kind: DiffChangeKind::UnsupportedConstruct,
                    entity: Some(decl.entity),
                    target: constraint_target(decl),
                    message: format!(
                        "Engine '{}' does not support type constraint on '{}'",
                        caps.target,
                        constraint_target(decl)
                    ),
                    details: None,
                });
                continue;
            }
            let obs_conf = obs.effective_confidence(observed.confidence);
            let severity = classify_removal(obs_conf);
            changes.push(SchemaChange {
                severity,
                kind: if severity == DiffSeverity::Destructive {
                    DiffChangeKind::AlterConstraintType
                } else {
                    DiffChangeKind::UnverifiableFact
                },
                entity: Some(decl.entity),
                target: constraint_target(decl),
                message: format!(
                    "Constraint '{}' property type differs (observed {:?}, declared {:?})",
                    constraint_target(decl),
                    obs.property_type,
                    decl.property_type
                ),
                details: None,
            });
            continue;
        }

        // Declared Key on an engine that lacks native Key (e.g. Memgraph, FalkorDB, Neo4j Community):
        // decompose into Unique + Exists and check each against observed constraints and capabilities.
        if decl.kind == ConstraintKind::Key && !caps.supports_key(decl.entity) {
            let unique_satisfied = observed.constraints.iter().enumerate().any(|(idx, obs)| {
                if obs.kind == ConstraintKind::Unique
                    && obs.entity == decl.entity
                    && obs.label_or_type == decl.label_or_type
                    && obs.properties == decl.properties
                {
                    matched_obs[idx] = true;
                    true
                } else {
                    false
                }
            });
            if !unique_satisfied {
                if caps.supports_unique(decl.entity) {
                    changes.push(SchemaChange {
                        severity: DiffSeverity::Additive,
                        kind: DiffChangeKind::AddConstraint,
                        entity: Some(decl.entity),
                        target: constraint_target(decl),
                        message: format!(
                            "Add uniqueness constraint for key '{}'",
                            constraint_target(decl)
                        ),
                        details: None,
                    });
                } else {
                    changes.push(SchemaChange {
                        severity: DiffSeverity::UnsupportedByEngine,
                        kind: DiffChangeKind::UnsupportedConstruct,
                        entity: Some(decl.entity),
                        target: constraint_target(decl),
                        message: format!(
                            "Engine '{}' does not support key/uniqueness constraints on '{}'",
                            caps.target,
                            constraint_target(decl)
                        ),
                        details: None,
                    });
                }
            }

            if !caps.supports_exists(decl.entity) {
                if caps.supports_unique(decl.entity) {
                    changes.push(SchemaChange {
                        severity: DiffSeverity::UnsupportedByEngine,
                        kind: DiffChangeKind::UnsupportedConstruct,
                        entity: Some(decl.entity),
                        target: constraint_target(decl),
                        message: format!(
                            "Engine '{}' does not support key/existence constraints on '{}'",
                            caps.target,
                            constraint_target(decl)
                        ),
                        details: None,
                    });
                }
            } else {
                for prop in &decl.properties {
                    let exists_satisfied =
                        observed.constraints.iter().enumerate().any(|(idx, obs)| {
                            if obs.kind == ConstraintKind::Exists
                                && obs.entity == decl.entity
                                && obs.label_or_type == decl.label_or_type
                                && obs.properties == [prop.clone()]
                            {
                                matched_obs[idx] = true;
                                true
                            } else {
                                false
                            }
                        });
                    if !exists_satisfied {
                        changes.push(SchemaChange {
                            severity: DiffSeverity::Additive,
                            kind: DiffChangeKind::AddConstraint,
                            entity: Some(decl.entity),
                            target: format!("{}({prop})", decl.label_or_type),
                            message: format!(
                                "Add existence constraint for key property '{}({prop})'",
                                decl.label_or_type
                            ),
                            details: None,
                        });
                    }
                }
            }
            continue;
        }

        if !caps.supports_constraint(decl) {
            changes.push(SchemaChange {
                severity: DiffSeverity::UnsupportedByEngine,
                kind: DiffChangeKind::UnsupportedConstruct,
                entity: Some(decl.entity),
                target: constraint_target(decl),
                message: format!(
                    "Engine '{}' does not support {:?} constraint on '{}'",
                    caps.target,
                    decl.kind,
                    constraint_target(decl)
                ),
                details: None,
            });
        } else {
            changes.push(SchemaChange {
                severity: DiffSeverity::Additive,
                kind: DiffChangeKind::AddConstraint,
                entity: Some(decl.entity),
                target: constraint_target(decl),
                message: format!(
                    "Add {:?} constraint on '{}'",
                    decl.kind,
                    constraint_target(decl)
                ),
                details: None,
            });
        }
    }

    for (idx, obs) in observed.constraints.iter().enumerate() {
        if matched_obs[idx] {
            continue;
        }
        // Observed Unique or Exists covered by a declared Key constraint.
        if matches!(obs.kind, ConstraintKind::Unique | ConstraintKind::Exists)
            && declared
                .constraints
                .iter()
                .any(|decl| key_covers(decl, obs))
        {
            continue;
        }
        let obs_conf = obs.effective_confidence(observed.confidence);
        let severity = classify_removal(obs_conf);
        let kind = if severity == DiffSeverity::Destructive {
            DiffChangeKind::DropConstraint
        } else {
            DiffChangeKind::UnverifiableFact
        };
        changes.push(SchemaChange {
            severity,
            kind,
            entity: Some(obs.entity),
            target: constraint_target(obs),
            message: if severity == DiffSeverity::Destructive {
                format!(
                    "Drop catalog {:?} constraint on '{}'",
                    obs.kind,
                    constraint_target(obs)
                )
            } else {
                format!(
                    "Observed {:?} constraint on '{}' has sampled confidence",
                    obs.kind,
                    constraint_target(obs)
                )
            },
            details: None,
        });
    }
}

#[cfg(feature = "serde")]
fn index_semantic_kind(idx: &IndexEntry, caps: &EngineCapabilities) -> String {
    let norm = normalize_index_kind(&idx.index_type);
    if matches!(caps.target, EngineTarget::Memgraph) && norm == "TEXT" {
        return "FULLTEXT".to_string();
    }
    norm
}

#[cfg(feature = "serde")]
fn index_target(idx: &IndexEntry) -> String {
    let owner = if idx.labels_or_types.is_empty() {
        "*".to_string()
    } else {
        idx.labels_or_types.join("|")
    };
    format!("{owner}({})", idx.properties.join(", "))
}

#[cfg(feature = "serde")]
fn extract_vector_params(idx: &IndexEntry) -> (Option<i64>, Option<VectorSimilarity>) {
    let Some(ref opts) = idx.options else {
        return (None, None);
    };
    let config = opts.get("indexConfig").unwrap_or(opts);
    let dims = config
        .get("vector.dimensions")
        .or_else(|| config.get("dimensions"))
        .and_then(Value::as_i64);
    let sim = config
        .get("vector.similarity_function")
        .or_else(|| config.get("similarity"))
        .and_then(Value::as_str)
        .and_then(VectorSimilarity::parse_str);
    (dims, sim)
}

#[cfg(feature = "serde")]
fn index_semantically_matches(a: &IndexEntry, b: &IndexEntry, caps: &EngineCapabilities) -> bool {
    a.entity == b.entity
        && a.labels_or_types == b.labels_or_types
        && a.properties == b.properties
        && index_semantic_kind(a, caps) == index_semantic_kind(b, caps)
}

#[cfg(feature = "serde")]
fn diff_indexes(
    declared: &SchemaDocument,
    observed: &SchemaDocument,
    caps: &EngineCapabilities,
    changes: &mut Vec<SchemaChange>,
) {
    let decl_indexes: Vec<&IndexEntry> = declared
        .indexes
        .iter()
        .filter(|i| i.owning_constraint.is_none())
        .collect();
    let obs_indexes: Vec<&IndexEntry> = observed
        .indexes
        .iter()
        .filter(|i| {
            i.owning_constraint.is_none()
                && !normalize_index_kind(&i.index_type).eq_ignore_ascii_case("LOOKUP")
        })
        .collect();

    let mut matched_obs = vec![false; obs_indexes.len()];

    for decl in decl_indexes {
        if let Some((idx, obs)) = obs_indexes
            .iter()
            .enumerate()
            .find(|(_, obs)| index_semantically_matches(decl, obs, caps))
        {
            matched_obs[idx] = true;
            if index_semantic_kind(decl, caps) == "VECTOR" {
                let (d_dims, d_sim) = extract_vector_params(decl);
                let (o_dims, o_sim) = extract_vector_params(obs);
                let dims_mismatch = d_dims.is_some() && o_dims.is_some() && d_dims != o_dims;
                let sim_mismatch = d_sim.is_some() && o_sim.is_some() && d_sim != o_sim;
                if dims_mismatch || sim_mismatch {
                    let obs_conf = obs.effective_confidence(observed.confidence);
                    let severity = classify_removal(obs_conf);
                    changes.push(SchemaChange {
                        severity,
                        kind: if severity == DiffSeverity::Destructive {
                            DiffChangeKind::AlterIndexOptions
                        } else {
                            DiffChangeKind::UnverifiableFact
                        },
                        entity: Some(decl.entity),
                        target: index_target(decl),
                        message: format!(
                            "Vector index '{}' options differ between declared and observed",
                            index_target(decl)
                        ),
                        details: None,
                    });
                }
            }
            continue;
        }

        if !caps.supports_index(decl) {
            changes.push(SchemaChange {
                severity: DiffSeverity::UnsupportedByEngine,
                kind: DiffChangeKind::UnsupportedConstruct,
                entity: Some(decl.entity),
                target: index_target(decl),
                message: format!(
                    "Engine '{}' does not support {} index on '{}'",
                    caps.target,
                    decl.index_type,
                    index_target(decl)
                ),
                details: None,
            });
        } else {
            changes.push(SchemaChange {
                severity: DiffSeverity::Additive,
                kind: DiffChangeKind::AddIndex,
                entity: Some(decl.entity),
                target: index_target(decl),
                message: format!("Add {} index on '{}'", decl.index_type, index_target(decl)),
                details: None,
            });
        }
    }

    for (idx, obs) in obs_indexes.iter().enumerate() {
        if matched_obs[idx] {
            continue;
        }
        // Label-only indexes (properties empty) have no model-level declaration syntax.
        if obs.properties.is_empty() {
            changes.push(SchemaChange {
                severity: DiffSeverity::Unverifiable,
                kind: DiffChangeKind::UnverifiableFact,
                entity: Some(obs.entity),
                target: index_target(obs),
                message: format!(
                    "Observed {} label-only index on '{}' has no declared model representation",
                    obs.index_type,
                    index_target(obs)
                ),
                details: None,
            });
            continue;
        }
        let obs_conf = obs.effective_confidence(observed.confidence);
        let severity = classify_removal(obs_conf);
        let kind = if severity == DiffSeverity::Destructive {
            DiffChangeKind::DropIndex
        } else {
            DiffChangeKind::UnverifiableFact
        };
        changes.push(SchemaChange {
            severity,
            kind,
            entity: Some(obs.entity),
            target: index_target(obs),
            message: if severity == DiffSeverity::Destructive {
                format!(
                    "Drop catalog {} index on '{}'",
                    obs.index_type,
                    index_target(obs)
                )
            } else {
                format!(
                    "Observed {} index on '{}' has sampled confidence",
                    obs.index_type,
                    index_target(obs)
                )
            },
            details: None,
        });
    }
}
