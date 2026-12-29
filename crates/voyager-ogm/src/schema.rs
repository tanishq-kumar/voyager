//! Centralized Schema Registry & Graph Model Metadata for Voyager OGM.
//!
//! Provides the single source of truth for graph entities (nodes and relationships),
//! property descriptors, data types, constraints, and index definitions across
//! multi-dialect DDL emitters and client bindings.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{OnceLock, RwLock};

#[cfg(feature = "serde")]
use serde::{Deserialize, Serialize};

use crate::ast::{Direction, LiteralValue};
use crate::error::{Error, Result};
use crate::topology::GraphTopology;

/// Data types supported for graph model properties across dialects.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum FieldType {
    /// Textual UTF-8 string.
    String,
    /// 64-bit signed integer.
    Int64,
    /// 64-bit floating point number.
    Float64,
    /// Boolean true/false value.
    Boolean,
    /// ISO 8601 / RFC 3339 timestamp with timezone.
    DateTime,
    /// Calendar date (YYYY-MM-DD).
    Date,
    /// Time of day (naive or with timezone offset).
    Time,
    /// Temporal duration / interval.
    Duration,
    /// Raw binary byte sequence.
    Bytes,
    /// Spatial 2D or 3D point.
    Point,
    /// Columnar or homogeneous array of nested items.
    List(Box<FieldType>),
    /// Dynamic key-value dictionary / map.
    Map,
    /// Dynamic or unspecified property type.
    Any,
    /// Vendor-specific or user-defined type extension.
    Custom(String),
}

impl FieldType {
    /// Returns the canonical uppercase base type name string.
    pub fn as_str(&self) -> &str {
        match self {
            Self::String => "STRING",
            Self::Int64 => "INTEGER",
            Self::Float64 => "FLOAT",
            Self::Boolean => "BOOLEAN",
            Self::DateTime => "DATETIME",
            Self::Date => "DATE",
            Self::Time => "TIME",
            Self::Duration => "DURATION",
            Self::Bytes => "BYTES",
            Self::Point => "POINT",
            Self::List(_) => "LIST",
            Self::Map => "MAP",
            Self::Any => "ANY",
            Self::Custom(s) => s.as_str(),
        }
    }

    /// Returns the full canonical type string, preserving element types on typed `List`s.
    pub fn canonical_name(&self) -> String {
        match self {
            Self::List(inner) => match inner.as_ref() {
                Self::Any => "LIST".to_string(),
                other => format!("LIST<{}>", other.canonical_name()),
            },
            other => other.as_str().to_string(),
        }
    }

    /// Returns the element type canonical string when this is a typed `List` (not `List(Any)`).
    pub fn list_element_type(&self) -> Option<String> {
        match self {
            Self::List(inner) if !matches!(inner.as_ref(), Self::Any) => {
                Some(inner.canonical_name())
            }
            _ => None,
        }
    }

    /// Parses a case-insensitive type string into a canonical `FieldType`.
    ///
    /// Supports parameterized lists (`LIST<STRING>`, `ARRAY<INTEGER>`,
    /// `LIST<STRING NOT NULL> NOT NULL`) and SQL array syntax (`TEXT[]`,
    /// `BIGINT[]`, `TEXT[][]`).
    pub fn parse_str(s: &str) -> Self {
        let mut upper = s.trim().to_ascii_uppercase();
        while let Some(stripped) = upper.strip_suffix(" NOT NULL") {
            upper = stripped.trim_end().to_string();
        }
        if upper.is_empty() {
            return Self::Any;
        }
        if let Some(elem) = upper.strip_suffix("[]") {
            return Self::List(Box::new(Self::parse_str(elem)));
        }
        for prefix in ["LIST<", "ARRAY<"] {
            if let Some(rest) = upper.strip_prefix(prefix)
                && let Some(inner) = rest.strip_suffix('>')
            {
                return Self::List(Box::new(Self::parse_str(inner)));
            }
        }
        match upper.as_str() {
            "STR" | "STRING" | "TEXT" | "VARCHAR" => Self::String,
            "INT" | "INT64" | "INTEGER" | "BIGINT" => Self::Int64,
            "FLOAT" | "FLOAT64" | "DOUBLE" | "REAL" => Self::Float64,
            "BOOL" | "BOOLEAN" => Self::Boolean,
            "DATETIME" | "TIMESTAMP" | "TIMESTAMPTZ" | "ZONED DATETIME" | "LOCAL DATETIME"
            | "ZONEDDATETIME" | "LOCALDATETIME" | "LOCAL_DATE_TIME" => Self::DateTime,
            "DATE" => Self::Date,
            "TIME"
            | "TIMETZ"
            | "LOCAL TIME"
            | "ZONED TIME"
            | "LOCALTIME"
            | "ZONEDTIME"
            | "TIME WITHOUT TIME ZONE"
            | "TIME WITH TIME ZONE" => Self::Time,
            "DURATION" | "INTERVAL" => Self::Duration,
            "BYTES" | "BYTEA" | "BLOB" | "BYTEARRAY" => Self::Bytes,
            "POINT" => Self::Point,
            "LIST" | "ARRAY" => Self::List(Box::new(Self::Any)),
            "MAP" | "DICT" | "OBJECT" => Self::Map,
            "ANY" | "PROPERTYVALUE" => Self::Any,
            _ => Self::Custom(upper),
        }
    }

    /// Checks whether a literal value conforms to this declared field type.
    pub fn matches_literal(&self, lit: &LiteralValue) -> bool {
        matches!(
            (self, lit),
            (_, LiteralValue::Null)
                | (_, LiteralValue::ParameterRef(_))
                | (Self::Any, _)
                | (Self::String, LiteralValue::String(_))
                | (Self::Int64, LiteralValue::Int64(_))
                | (
                    Self::Float64,
                    LiteralValue::Float64(_) | LiteralValue::Int64(_)
                )
                | (Self::Boolean, LiteralValue::Bool(_))
                | (
                    Self::DateTime | Self::Date | Self::Time | Self::Duration,
                    LiteralValue::String(_)
                )
                | (Self::Bytes, LiteralValue::List(_) | LiteralValue::String(_))
                | (Self::Point, LiteralValue::Map(_) | LiteralValue::String(_))
                | (Self::List(_), LiteralValue::List(_))
                | (Self::Map, LiteralValue::Map(_))
                | (Self::Custom(_), _)
        )
    }
}

impl fmt::Display for FieldType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Supported secondary index types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum IndexType {
    /// Standard B-Tree / Range index for equality and range filtering.
    BTree,
    /// Full-text search index.
    Text,
    /// Spatial 2D/3D point index.
    Point,
    /// Approximate Nearest Neighbor (ANN) vector index.
    Vector,
}

impl IndexType {
    /// Returns the canonical index type name.
    pub fn as_str(&self) -> &str {
        match self {
            Self::BTree => "BTREE",
            Self::Text => "TEXT",
            Self::Point => "POINT",
            Self::Vector => "VECTOR",
        }
    }

    /// Parses a case-insensitive index type string.
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_uppercase().as_str() {
            "BTREE" | "RANGE" | "DEFAULT" => Some(Self::BTree),
            "TEXT" | "FULLTEXT" => Some(Self::Text),
            "POINT" | "SPATIAL" => Some(Self::Point),
            "VECTOR" => Some(Self::Vector),
            _ => None,
        }
    }
}

impl fmt::Display for IndexType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Target DDL dialect family for index and constraint generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum DdlDialect {
    /// Standard openCypher / Neo4j dialect.
    Cypher,
    /// Relational SQL dialect (PostgreSQL, SQL:2023 PGQ).
    Sql,
    /// FalkorDB Redis Graph dialect.
    FalkorDb,
    /// Apache AGE dialect (PostgreSQL ag_catalog tables).
    Age,
    /// Memgraph dialect (v3.2+ vector index and openCypher syntax).
    Memgraph,
    /// DuckDB dialect (vss extension for vector index and relational SQL).
    DuckDb,
}

impl DdlDialect {
    /// Returns the canonical lowercase identifier for this DDL dialect.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cypher => "cypher",
            Self::Sql => "sql",
            Self::FalkorDb => "falkordb",
            Self::Age => "age",
            Self::Memgraph => "memgraph",
            Self::DuckDb => "duckdb",
        }
    }

    /// Parses a dialect name string into the corresponding `DdlDialect` variant.
    ///
    /// Shares query-dialect spelling resolution with [`crate::Dialect`] while
    /// preserving DDL-only targets (`Memgraph`, `"postgres"`, `"postgresql"`,
    /// `"duckdb"`) and rejecting query-only `iso_gql` / `gql`.
    pub fn parse_str(s: &str) -> Option<Self> {
        s.parse().ok()
    }
}

impl fmt::Display for DdlDialect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for DdlDialect {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let trimmed = s.trim();
        let norm = trimmed.to_ascii_lowercase();
        match norm.as_str() {
            "memgraph" => Ok(Self::Memgraph),
            "postgres" | "postgresql" => Ok(Self::Sql),
            "duckdb" => Ok(Self::DuckDb),
            _ => norm
                .parse::<crate::Dialect>()
                .and_then(Self::try_from)
                .map_err(|_| Error::UnsupportedDialect {
                    dialect: format!("'{trimmed}'"),
                    feature: "DDL generation. Supported DDL dialects: cypher/opencypher/neo4j, memgraph, sql/postgres/postgresql/sql_pgq/pgq, falkordb/falkor, age/apache_age/postgres_age, and duckdb/duckpgq/duck_pgq".to_string(),
                }),
        }
    }
}

impl From<DdlDialect> for crate::Dialect {
    fn from(ddl: DdlDialect) -> Self {
        match ddl {
            DdlDialect::Cypher | DdlDialect::Memgraph => Self::Cypher,
            DdlDialect::FalkorDb => Self::FalkorDb,
            DdlDialect::Age => Self::Age {
                graph_name: crate::emitters::DEFAULT_AGE_GRAPH.to_string(),
            },
            DdlDialect::Sql => Self::SqlPgq,
            DdlDialect::DuckDb => Self::DuckPgq,
        }
    }
}

impl TryFrom<crate::Dialect> for DdlDialect {
    type Error = Error;

    fn try_from(dialect: crate::Dialect) -> Result<Self> {
        match dialect {
            crate::Dialect::Cypher | crate::Dialect::Cypher25 => Ok(Self::Cypher),
            crate::Dialect::FalkorDb => Ok(Self::FalkorDb),
            crate::Dialect::Age { .. } => Ok(Self::Age),
            crate::Dialect::SqlPgq => Ok(Self::Sql),
            crate::Dialect::DuckPgq => Ok(Self::DuckDb),
            crate::Dialect::IsoGql => Err(Error::UnsupportedDialect {
                dialect: dialect.canonical_name().to_string(),
                feature: "DDL generation (ISO GQL has no schema DDL emitter)".to_string(),
            }),
        }
    }
}

/// Default vector embedding dimensionality when unspecified.
pub const DEFAULT_VECTOR_DIMENSIONS: usize = 1536;

/// Default capacity for Memgraph vector indexes.
pub const DEFAULT_MEMGRAPH_VECTOR_CAPACITY: usize = 10000;

/// Canonical default vector index identifier across supported dialects.
///
/// Ensures uniform lowercase naming between DDL statement emitters and query builders:
/// - Cypher / Memgraph / FalkorDB: `"index_{label}_{prop}"`
/// - DuckDB / SQL / Apache AGE: `"idx_{label}_{prop}_vector"`
pub fn canonical_vector_index_name(label: &str, prop: &str, dialect: DdlDialect) -> String {
    let lbl = label.to_ascii_lowercase();
    let prp = prop.to_ascii_lowercase();
    match dialect {
        DdlDialect::Cypher | DdlDialect::Memgraph | DdlDialect::FalkorDb => {
            format!("index_{lbl}_{prp}")
        }
        DdlDialect::DuckDb | DdlDialect::Sql | DdlDialect::Age => {
            format!("idx_{lbl}_{prp}_vector")
        }
    }
}

/// Canonical default full-text index identifier across supported dialects.
///
/// Ensures uniform lowercase naming between DDL statement emitters and query builders:
/// - Cypher / Memgraph / FalkorDB: `"index_{label}_{props}"`
/// - DuckDB / SQL / Apache AGE: `"idx_{label}_{props}_fts"`
pub fn canonical_fulltext_index_name(
    label_or_type: &str,
    properties: &[String],
    dialect: DdlDialect,
) -> String {
    let lbl = label_or_type.to_ascii_lowercase();
    let props = properties
        .iter()
        .map(|p| p.to_ascii_lowercase())
        .collect::<Vec<_>>()
        .join("_");
    let suffix = if props.is_empty() {
        "fulltext".to_string()
    } else {
        props
    };
    match dialect {
        DdlDialect::Cypher | DdlDialect::Memgraph | DdlDialect::FalkorDb => {
            format!("index_{lbl}_{suffix}")
        }
        DdlDialect::DuckDb | DdlDialect::Sql | DdlDialect::Age => {
            format!("idx_{lbl}_{suffix}_fts")
        }
    }
}

/// Configuration for a full-text search index across one or more properties.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct FullTextIndexConfig {
    /// Index name identifier.
    pub name: String,
    /// Property fields indexed by this full-text index.
    pub properties: Vec<String>,
    /// Language or analyzer configuration (e.g. "standard", "english", "unicode").
    pub analyzer: Option<String>,
}

impl FullTextIndexConfig {
    /// Creates a new full-text index configuration with a name and indexed property list.
    pub fn new(name: impl Into<String>, properties: Vec<String>) -> Self {
        Self {
            name: name.into(),
            properties,
            analyzer: None,
        }
    }

    /// Sets the text analyzer or language for this full-text index.
    pub fn with_analyzer(mut self, analyzer: impl Into<String>) -> Self {
        self.analyzer = Some(analyzer.into());
        self
    }
}

/// Quote-aware lexical adapter for Memgraph MAGE Tantivy queries.
///
/// Tantivy namespaces node and edge properties under `data.<property>`.
/// This scanner adapts user-facing field queries (e.g. `title:Tantivy`) to
/// `data.title:Tantivy` while strictly respecting:
/// - Quoted string literals: text inside `"..."` is never modified.
/// - Escaped characters: `\:` and `\"` are treated as literal characters.
/// - Pre-existing namespaces: `data.title:` is not duplicated to `data.data.title:`.
/// - Property whitelist: if `properties` is non-empty, only matching property names are prefixed.
pub fn adapt_tantivy_query(query: &str, properties: &[String]) -> String {
    if !query.contains(':') {
        return query.to_string();
    }

    let mut result = String::with_capacity(query.len() + 16);
    let chars: Vec<char> = query.chars().collect();
    let len = chars.len();
    let mut i = 0;
    let mut in_quote = false;
    let mut escaped = false;

    let prop_set: Option<std::collections::HashSet<String>> = if !properties.is_empty() {
        Some(properties.iter().map(|p| p.to_ascii_lowercase()).collect())
    } else {
        None
    };

    while i < len {
        let c = chars[i];

        if escaped {
            escaped = false;
            result.push(c);
            i += 1;
            continue;
        }

        if c == '\\' {
            escaped = true;
            result.push(c);
            i += 1;
            continue;
        }

        if c == '"' {
            in_quote = !in_quote;
            result.push(c);
            i += 1;
            continue;
        }

        if !in_quote && (c.is_alphabetic() || c == '_') {
            let at_boundary = i == 0 || {
                let prev = chars[i - 1];
                !prev.is_alphanumeric() && prev != '_' && prev != '.'
            };

            if at_boundary {
                let start = i;
                while i < len && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '.')
                {
                    i += 1;
                }
                let token: String = chars[start..i].iter().collect();

                if i < len && chars[i] == ':' && (i + 1 >= len || chars[i + 1] != ':') {
                    let already_namespaced = token.starts_with("data.");
                    let should_prefix = if already_namespaced {
                        false
                    } else if let Some(ref set) = prop_set {
                        set.contains(&token.to_ascii_lowercase())
                    } else {
                        !token.is_empty()
                            && token.chars().all(|ch| ch.is_alphanumeric() || ch == '_')
                    };

                    if should_prefix {
                        result.push_str("data.");
                    }
                    result.push_str(&token);
                    result.push(':');
                    i += 1;
                    continue;
                } else {
                    result.push_str(&token);
                    continue;
                }
            }
        }

        result.push(c);
        i += 1;
    }

    result
}

/// Resolved procedure invocation and parameter arguments for cross-dialect full-text search.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct ResolvedFullTextSearch {
    /// Target database procedure (e.g. `text_search.search`, `db.index.fulltext.queryNodes`).
    pub procedure: String,
    /// First argument identifier (index name for Neo4j/Memgraph, label or relationship type for FalkorDB).
    pub target_argument: String,
    /// Engine-adapted search expression (with Tantivy `data.` prefix if Memgraph).
    pub query_string: String,
    /// Default entity variable name yielded by the engine (`node`, `edge`, or `relationship`).
    pub yield_entity: &'static str,
}

/// Resolves full-text search procedure call semantics for the target database dialect.
pub fn resolve_fulltext_search(
    dialect: DdlDialect,
    is_relationship: bool,
    target_name: &str,
    falkordb_target: &str,
    query_string: &str,
    properties: &[String],
) -> ResolvedFullTextSearch {
    match dialect {
        DdlDialect::Memgraph => {
            let has_colon = query_string.contains(':');
            let adapted = if has_colon {
                adapt_tantivy_query(query_string, properties)
            } else {
                query_string.to_string()
            };
            if is_relationship {
                let proc = if has_colon {
                    "text_search.search_edges"
                } else {
                    "text_search.search_all_edges"
                };
                ResolvedFullTextSearch {
                    procedure: proc.to_string(),
                    target_argument: target_name.to_string(),
                    query_string: adapted,
                    yield_entity: "edge",
                }
            } else {
                let proc = if has_colon {
                    "text_search.search"
                } else {
                    "text_search.search_all"
                };
                ResolvedFullTextSearch {
                    procedure: proc.to_string(),
                    target_argument: target_name.to_string(),
                    query_string: adapted,
                    yield_entity: "node",
                }
            }
        }
        DdlDialect::FalkorDb => {
            if is_relationship {
                ResolvedFullTextSearch {
                    procedure: "db.idx.fulltext.queryRelationships".to_string(),
                    target_argument: falkordb_target.to_string(),
                    query_string: query_string.to_string(),
                    yield_entity: "relationship",
                }
            } else {
                ResolvedFullTextSearch {
                    procedure: "db.idx.fulltext.queryNodes".to_string(),
                    target_argument: falkordb_target.to_string(),
                    query_string: query_string.to_string(),
                    yield_entity: "node",
                }
            }
        }
        _ => {
            if is_relationship {
                ResolvedFullTextSearch {
                    procedure: "db.index.fulltext.queryRelationships".to_string(),
                    target_argument: target_name.to_string(),
                    query_string: query_string.to_string(),
                    yield_entity: "relationship",
                }
            } else {
                ResolvedFullTextSearch {
                    procedure: "db.index.fulltext.queryNodes".to_string(),
                    target_argument: target_name.to_string(),
                    query_string: query_string.to_string(),
                    yield_entity: "node",
                }
            }
        }
    }
}

/// Supported vector similarity functions for Approximate Nearest Neighbor (ANN) search.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum VectorSimilarity {
    /// Cosine similarity (1 - cosine distance).
    #[default]
    Cosine,
    /// Euclidean / L2 distance.
    Euclidean,
    /// Dot product / Inner product.
    Dot,
}

impl VectorSimilarity {
    /// Parses a case-insensitive similarity metric name.
    pub fn parse_str(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "cosine" => Some(Self::Cosine),
            "euclidean" | "l2" => Some(Self::Euclidean),
            "dot" | "inner_product" | "ip" => Some(Self::Dot),
            _ => None,
        }
    }

    /// Returns the canonical similarity metric name.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Cosine => "cosine",
            Self::Euclidean => "euclidean",
            Self::Dot => "dot",
        }
    }

    /// Returns the dialect-specific metric name for this similarity function.
    ///
    /// # Dialect Specifics
    /// - **Neo4j / openCypher**: `"cosine"` and `"euclidean"`. Note: Neo4j 5.x vector indexes
    ///   do not have native dot product support; `Dot` degrades to `"cosine"` as a deliberate fallback.
    /// - **FalkorDB**: `"cosine"`, `"euclidean"`, and `"ip"` (native inner product `similarityFunction`).
    /// - **Memgraph**: `"cos"`, `"l2"`, and `"ip"`.
    /// - **DuckDB**: `"cosine"`, `"l2sq"`, and `"ip"` (DuckDB `vss` HNSW extension).
    /// - **SQL / Apache AGE**: `"vector_cosine_ops"`, `"vector_l2_ops"`, and `"vector_ip_ops"` (`pgvector` HNSW operator classes).
    pub fn metric_for(&self, dialect: DdlDialect) -> &'static str {
        match dialect {
            DdlDialect::Cypher => match self {
                Self::Cosine => "cosine",
                Self::Euclidean => "euclidean",
                Self::Dot => "cosine", // Deliberate degradation: Neo4j 5.x openCypher vector indexes only support cosine & euclidean
            },
            DdlDialect::FalkorDb => match self {
                Self::Cosine => "cosine",
                Self::Euclidean => "euclidean",
                Self::Dot => "ip",
            },
            DdlDialect::Memgraph => match self {
                Self::Cosine => "cos",
                Self::Euclidean => "l2",
                Self::Dot => "ip",
            },
            DdlDialect::DuckDb => match self {
                Self::Cosine => "cosine",
                Self::Euclidean => "l2sq",
                Self::Dot => "ip",
            },
            DdlDialect::Sql | DdlDialect::Age => match self {
                Self::Cosine => "vector_cosine_ops",
                Self::Euclidean => "vector_l2_ops",
                Self::Dot => "vector_ip_ops",
            },
        }
    }
}

impl fmt::Display for VectorSimilarity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// Configuration options for an Approximate Nearest Neighbor (ANN) vector index.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct VectorIndexConfig {
    /// Dimensionality of the vector embeddings (e.g. 1536, 768, 384).
    pub dimensions: usize,
    /// Similarity distance metric (cosine, euclidean, dot).
    pub similarity: VectorSimilarity,
    /// Optional explicit index identifier name.
    pub index_name: Option<String>,
}

impl VectorIndexConfig {
    /// Creates a new vector index configuration with dimension and similarity.
    pub fn new(dimensions: usize, similarity: VectorSimilarity) -> Self {
        Self {
            dimensions,
            similarity,
            index_name: None,
        }
    }

    /// Sets an explicit index identifier name.
    pub fn with_index_name(mut self, name: impl Into<String>) -> Self {
        self.index_name = Some(name.into());
        self
    }
}

#[cfg(feature = "serde")]
fn is_false(value: &bool) -> bool {
    !*value
}

/// Metadata descriptor for a single entity property field.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct FieldDescriptor {
    /// Property name in the database.
    pub name: String,
    /// Data type of the property.
    pub field_type: FieldType,
    /// Whether this field accepts null values.
    pub nullable: bool,
    /// Whether nullability was explicitly requested rather than inferred.
    ///
    /// `Some(false)` is what makes a field eligible for an executable existence
    /// constraint; inferred non-nullability only affects declarative schema output.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub nullable_explicit: Option<bool>,
    /// Whether non-nullability was inferred from a type annotation.
    ///
    /// This is a persistence marker only: it lets a restored snapshot keep
    /// inference distinct from a pre-inference explicit `nullable=False`.
    #[doc(hidden)]
    #[cfg_attr(feature = "serde", serde(default, skip_serializing_if = "is_false"))]
    pub nullable_inferred: bool,
    /// Whether this field serves as the entity's primary key.
    pub primary_key: bool,
    /// Whether this field has a unique constraint.
    pub unique: bool,
    /// Whether this field is backed by a secondary index.
    pub indexed: bool,
    /// The specific index kind when indexed.
    pub index_type: Option<IndexType>,
    /// Optional default literal value.
    pub default_value: Option<LiteralValue>,
    /// Optional configuration when backed by a vector index.
    pub vector_config: Option<VectorIndexConfig>,
    /// Optional human-readable description of this property.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub description: Option<String>,
}

impl FieldDescriptor {
    /// Constructs a new field descriptor with default settings.
    pub fn new(name: impl Into<String>, field_type: FieldType) -> Self {
        Self {
            name: name.into(),
            field_type,
            nullable: true,
            nullable_explicit: None,
            nullable_inferred: false,
            primary_key: false,
            unique: false,
            indexed: false,
            index_type: None,
            default_value: None,
            vector_config: None,
            description: None,
        }
    }

    /// Sets an optional human-readable description for this field.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Marks this field as a primary key (implies unique and non-nullable).
    pub fn primary_key(mut self) -> Self {
        self.primary_key = true;
        self.unique = true;
        self.nullable = false;
        self
    }

    /// Marks this field as unique.
    pub fn unique(mut self) -> Self {
        self.unique = true;
        self
    }

    /// Sets nullability on this field and records it as explicit.
    ///
    /// The explicit flag keeps Rust-defined `.nullable(false)` fields in the
    /// executable existence-constraint DDL, exactly as before inference existed.
    pub fn nullable(mut self, nullable: bool) -> Self {
        self.nullable = nullable;
        self.nullable_explicit = Some(nullable);
        self.nullable_inferred = false;
        self
    }

    /// Whether the field is eligible for an executable existence constraint.
    ///
    /// Only primary keys and explicitly non-nullable fields qualify. Inferred
    /// non-nullability is declarative-only so Neo4j Community never receives an
    /// Enterprise-only constraint for every plain-annotated property.
    pub fn emits_existence_constraint(&self) -> bool {
        !self.nullable && (self.primary_key || self.nullable_explicit == Some(false))
    }

    /// Marks this field as indexed with the default B-Tree index.
    pub fn indexed(mut self) -> Self {
        self.indexed = true;
        self.index_type = Some(IndexType::BTree);
        self
    }

    /// Sets a specific index type on this field.
    pub fn with_index_type(mut self, index_type: IndexType) -> Self {
        self.indexed = true;
        self.index_type = Some(index_type);
        self
    }

    /// Sets a default literal value for this field.
    pub fn with_default(mut self, val: LiteralValue) -> Self {
        self.default_value = Some(val);
        self
    }

    /// Marks this field as indexed with a vector index and specified dimensions and similarity.
    pub fn with_vector_index(
        mut self,
        dimensions: usize,
        similarity: VectorSimilarity,
        index_name: Option<String>,
    ) -> Self {
        self.indexed = true;
        self.index_type = Some(IndexType::Vector);
        self.vector_config = Some(VectorIndexConfig {
            dimensions,
            similarity,
            index_name,
        });
        self
    }

    /// Sets nullability and explicit/inferred persistence flags directly.
    pub fn with_nullable_flags(
        mut self,
        nullable: bool,
        nullable_explicit: Option<bool>,
        nullable_inferred: bool,
    ) -> Self {
        self.nullable = nullable;
        self.nullable_explicit = nullable_explicit;
        self.nullable_inferred = nullable_inferred;
        self
    }

    /// Sets the `primary_key` flag directly without altering `unique` or `nullable`.
    pub fn with_primary_key_flag(mut self, primary_key: bool) -> Self {
        self.primary_key = primary_key;
        self
    }

    /// Sets the `unique` flag directly.
    pub fn with_unique_flag(mut self, unique: bool) -> Self {
        self.unique = unique;
        self
    }

    /// Sets the `indexed` flag and optional `index_type` directly.
    pub fn with_indexed_and_type(mut self, indexed: bool, index_type: Option<IndexType>) -> Self {
        self.indexed = indexed;
        self.index_type = index_type;
        self
    }

    /// Attaches a pre-built [`VectorIndexConfig`].
    pub fn with_vector_config(mut self, config: VectorIndexConfig) -> Self {
        self.indexed = true;
        self.index_type = Some(IndexType::Vector);
        self.vector_config = Some(config);
        self
    }

    /// Returns true if this field is indexed with a vector index.
    pub fn is_vector_index(&self) -> bool {
        self.indexed && self.index_type == Some(IndexType::Vector)
    }
}

#[cfg(feature = "serde")]
mod serde_direction_lowercase {
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    use crate::ast::Direction;

    pub fn serialize<S>(direction: &Direction, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let value = match direction {
            Direction::Outgoing => "outgoing",
            Direction::Incoming => "incoming",
            Direction::Undirected => "undirected",
        };
        serializer.serialize_str(value)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Direction, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        match raw.to_ascii_lowercase().as_str() {
            "outgoing" => Ok(Direction::Outgoing),
            "incoming" => Ok(Direction::Incoming),
            "undirected" => Ok(Direction::Undirected),
            _ => Err(D::Error::unknown_variant(
                &raw,
                &["outgoing", "incoming", "undirected"],
            )),
        }
    }
}

/// Declarative relationship navigation metadata attached to a node model.
///
/// A declaration records the Python attribute name, the graph edge type, the
/// traversal direction from the declaring node, the target node model name and
/// an optional relationship model name that carries edge properties.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct RelationshipDeclaration {
    /// Attribute name on the declaring node model (e.g. `"friends"`).
    pub name: String,
    /// Graph relationship type (e.g. `"KNOWS"`).
    pub rel_type: String,
    /// Direction as seen from the declaring node.
    #[cfg_attr(feature = "serde", serde(with = "serde_direction_lowercase"))]
    pub direction: Direction,
    /// Target node model name (e.g. `"Person"`).
    pub target_model: String,
    /// Optional relationship model name carrying edge properties.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub relationship_model: Option<String>,
}

impl RelationshipDeclaration {
    /// Creates a declaration with no relationship model.
    pub fn new(
        name: impl Into<String>,
        rel_type: impl Into<String>,
        direction: Direction,
        target_model: impl Into<String>,
    ) -> Self {
        Self {
            name: name.into(),
            rel_type: rel_type.into(),
            direction,
            target_model: target_model.into(),
            relationship_model: None,
        }
    }

    /// Attaches an optional relationship model name.
    pub fn with_relationship_model(mut self, model: impl Into<String>) -> Self {
        self.relationship_model = Some(model.into());
        self
    }
}

/// A model selected by resolving a graph element's label set against declared signatures.
///
/// A model's declared labels are its required signature: every declared label must be
/// present on the element, and [`NodeSchema::primary_label`] (the first declared label)
/// is the storage label. Resolution never depends on registration or import order.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct ModelBinding {
    /// Unique model identity when the source carries one (for example `package.module.User`).
    pub model_id: Option<String>,
    /// Declared model name.
    pub name: String,
    /// Declared required-signature labels in declaration order; the first is the storage label.
    pub labels: Vec<String>,
    /// Declared primary key property, if any.
    pub primary_key: Option<String>,
}

impl ModelBinding {
    /// Returns the storage label (the first declared label) when the signature is non-empty.
    pub fn storage_label(&self) -> Option<&str> {
        self.labels.first().map(String::as_str)
    }
}

/// Metadata schema defining a Graph Node entity.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct NodeSchema {
    /// High-level model class name (e.g. "User", "Person").
    pub name: String,
    /// Graph database labels associated with this node (e.g. `["Person", "Actor"]`).
    pub labels: Vec<String>,
    /// Property fields keyed by property name.
    pub fields: BTreeMap<String, FieldDescriptor>,
    /// Primary key property name if declared.
    pub primary_key: Option<String>,
    /// Full-text search index configurations (single or multi-property).
    #[cfg_attr(feature = "serde", serde(default))]
    pub fulltext_indexes: Vec<FullTextIndexConfig>,
    /// Declarative relationship navigation attributes declared on this model.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Vec::is_empty")
    )]
    pub relationship_declarations: Vec<RelationshipDeclaration>,
    /// Optional human-readable description of this node model.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub description: Option<String>,
}

impl NodeSchema {
    /// Creates a new node schema with an entity name and label list.
    pub fn new(name: impl Into<String>, labels: Vec<String>) -> Self {
        Self {
            name: name.into(),
            labels,
            fields: BTreeMap::new(),
            primary_key: None,
            fulltext_indexes: Vec::new(),
            relationship_declarations: Vec::new(),
            description: None,
        }
    }

    /// Sets an optional human-readable description for this node schema.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Appends a field descriptor to this node schema.
    pub fn with_field(mut self, field: FieldDescriptor) -> Self {
        if field.primary_key {
            self.primary_key = Some(field.name.clone());
        }
        self.fields.insert(field.name.clone(), field);
        self
    }

    /// Appends a full-text search index configuration to this node schema.
    pub fn with_fulltext_index(mut self, config: FullTextIndexConfig) -> Self {
        self.fulltext_indexes.push(config);
        self
    }

    /// Appends a declarative relationship navigation attribute to this node schema.
    pub fn with_relationship_declaration(mut self, declaration: RelationshipDeclaration) -> Self {
        self.relationship_declarations.push(declaration);
        self
    }

    /// Returns the declaration for a navigation attribute, if declared.
    pub fn relationship_declaration(&self, name: &str) -> Option<&RelationshipDeclaration> {
        self.relationship_declarations
            .iter()
            .find(|declaration| declaration.name == name)
    }

    /// Returns the primary label for this node (defaults to the first label or the model name).
    pub fn primary_label(&self) -> &str {
        self.labels
            .first()
            .map(|s| s.as_str())
            .unwrap_or(&self.name)
    }

    /// Returns the field descriptor for the declared primary key, if any.
    pub fn primary_key_field(&self) -> Option<&FieldDescriptor> {
        self.primary_key.as_ref().and_then(|pk| self.fields.get(pk))
    }

    /// Returns all field descriptors with uniqueness constraints.
    pub fn unique_fields(&self) -> Vec<&FieldDescriptor> {
        self.fields
            .values()
            .filter(|f| f.unique || f.primary_key)
            .collect()
    }

    /// Returns all field descriptors with secondary indexes (excluding primary keys).
    pub fn indexed_fields(&self) -> Vec<&FieldDescriptor> {
        self.fields
            .values()
            .filter(|f| f.indexed && !f.primary_key && !f.unique)
            .collect()
    }

    /// Derives the primary key property name from the field descriptors.
    ///
    /// More than one descriptor marked `primary_key` is rejected because a model
    /// may only declare a single primary key.
    pub fn derived_primary_key(&self) -> Result<Option<String>> {
        derive_primary_key(&self.name, &self.fields, self.primary_key.as_deref())
    }

    /// Resolves which supplied properties form this node's MERGE key.
    ///
    /// The precedence is: a supplied primary key, otherwise supplied unique
    /// fields, otherwise every supplied non-defaulted property. Properties
    /// still carrying a declared default are create-only and never participate
    /// in the key or in the match payload.
    pub fn merge_key_fields(&self, supplied: &[String], defaulted: &[String]) -> Vec<String> {
        merge_key_names(&self.fields, supplied, defaulted)
    }
}

/// Metadata schema defining a Graph Relationship / Edge entity.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct RelationshipSchema {
    /// High-level model class name (e.g. "Follows", "WorksAt").
    pub name: String,
    /// Graph relationship type identifier (e.g. `"FOLLOWS"`, `"WORKS_AT"`).
    pub type_name: String,
    /// Allowed source node labels for this relationship.
    pub source_labels: Vec<String>,
    /// Allowed target node labels for this relationship.
    pub target_labels: Vec<String>,
    /// Property fields keyed by property name.
    pub fields: BTreeMap<String, FieldDescriptor>,
    /// Whether this relationship is directed.
    pub directed: bool,
    /// Full-text search index configurations (single or multi-property).
    #[cfg_attr(feature = "serde", serde(default))]
    pub fulltext_indexes: Vec<FullTextIndexConfig>,
    /// Optional human-readable description of this relationship model.
    #[cfg_attr(
        feature = "serde",
        serde(default, skip_serializing_if = "Option::is_none")
    )]
    pub description: Option<String>,
}

impl RelationshipSchema {
    /// Creates a new relationship schema with an entity name and type name.
    pub fn new(name: impl Into<String>, type_name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            type_name: type_name.into(),
            source_labels: Vec::new(),
            target_labels: Vec::new(),
            fields: BTreeMap::new(),
            directed: true,
            fulltext_indexes: Vec::new(),
            description: None,
        }
    }

    /// Sets an optional human-readable description for this relationship schema.
    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    /// Sets the allowed source and target node labels for this relationship.
    pub fn with_endpoints(
        mut self,
        source_labels: Vec<String>,
        target_labels: Vec<String>,
    ) -> Self {
        self.source_labels = source_labels;
        self.target_labels = target_labels;
        self
    }

    /// Appends a field descriptor to this relationship schema.
    pub fn with_field(mut self, field: FieldDescriptor) -> Self {
        self.fields.insert(field.name.clone(), field);
        self
    }

    /// Appends a full-text search index configuration to this relationship schema.
    pub fn with_fulltext_index(mut self, config: FullTextIndexConfig) -> Self {
        self.fulltext_indexes.push(config);
        self
    }

    /// Sets whether this relationship is directed.
    pub fn directed(mut self, directed: bool) -> Self {
        self.directed = directed;
        self
    }

    /// Returns all field descriptors with non-null or uniqueness constraints.
    pub fn required_fields(&self) -> Vec<&FieldDescriptor> {
        self.fields
            .values()
            .filter(|f| !f.nullable || f.unique || f.primary_key)
            .collect()
    }

    /// Derives the primary key property name from the relationship field descriptors.
    ///
    /// More than one descriptor marked `primary_key` is rejected because a model
    /// may only declare a single primary key.
    pub fn derived_primary_key(&self) -> Result<Option<String>> {
        derive_primary_key(&self.name, &self.fields, None)
    }

    /// Resolves which supplied properties form this relationship's MERGE key.
    ///
    /// The precedence matches [`NodeSchema::merge_key_fields`]: a supplied
    /// primary key, otherwise supplied unique fields, otherwise every supplied
    /// non-defaulted property.
    pub fn merge_key_fields(&self, supplied: &[String], defaulted: &[String]) -> Vec<String> {
        merge_key_names(&self.fields, supplied, defaulted)
    }

    /// Checks if the given source and target node labels are allowed by this relationship.
    pub fn allows_endpoints(&self, src_labels: &[String], tgt_labels: &[String]) -> bool {
        let src_ok = self.source_labels.is_empty()
            || src_labels.is_empty()
            || src_labels.iter().any(|l| {
                self.source_labels
                    .iter()
                    .any(|sl| sl.eq_ignore_ascii_case(l))
            });

        let tgt_ok = self.target_labels.is_empty()
            || tgt_labels.is_empty()
            || tgt_labels.iter().any(|l| {
                self.target_labels
                    .iter()
                    .any(|tl| tl.eq_ignore_ascii_case(l))
            });

        src_ok && tgt_ok
    }
}

fn has_duplicate_node_names(nodes: &BTreeMap<String, NodeSchema>) -> bool {
    let mut names = std::collections::BTreeSet::new();
    nodes
        .values()
        .any(|schema| !names.insert(schema.name.as_str()))
}

fn has_duplicate_relationship_names(relationships: &BTreeMap<String, RelationshipSchema>) -> bool {
    let mut names = std::collections::BTreeSet::new();
    relationships
        .values()
        .any(|schema| !names.insert(schema.name.as_str()))
}

fn derive_primary_key(
    model_name: &str,
    fields: &BTreeMap<String, FieldDescriptor>,
    declared: Option<&str>,
) -> Result<Option<String>> {
    let declared_keys: Vec<&str> = fields
        .values()
        .filter(|f| f.primary_key)
        .map(|f| f.name.as_str())
        .collect();
    match declared_keys.len() {
        0 => Ok(declared
            .filter(|name| fields.contains_key(*name))
            .map(str::to_string)),
        1 => Ok(Some(declared_keys[0].to_string())),
        _ => Err(Error::SchemaError(format!(
            "Model '{model_name}' declares multiple primary key fields: {}",
            declared_keys.join(", ")
        ))),
    }
}

fn merge_key_names(
    fields: &BTreeMap<String, FieldDescriptor>,
    supplied: &[String],
    defaulted: &[String],
) -> Vec<String> {
    let available: Vec<&String> = supplied
        .iter()
        .filter(|name| !defaulted.iter().any(|d| d == *name))
        .collect();
    let is_available =
        |field: &FieldDescriptor| available.iter().any(|name| name.as_str() == field.name);

    let primary: Vec<&str> = fields
        .values()
        .filter(|f| f.primary_key && is_available(f))
        .map(|f| f.name.as_str())
        .collect();
    if !primary.is_empty() {
        return supplied
            .iter()
            .filter(|name| primary.contains(&name.as_str()))
            .cloned()
            .collect();
    }

    let unique: Vec<&str> = fields
        .values()
        .filter(|f| (f.unique || f.primary_key) && is_available(f))
        .map(|f| f.name.as_str())
        .collect();
    if !unique.is_empty() {
        return supplied
            .iter()
            .filter(|name| unique.contains(&name.as_str()))
            .cloned()
            .collect();
    }

    available.into_iter().cloned().collect()
}

/// One `(model identity, model name, declared labels, primary key)` signature candidate.
type SignatureCandidate<'a> = (Option<&'a str>, &'a str, &'a [String], Option<&'a str>);

/// Removes duplicate labels while preserving first-occurrence order.
pub(crate) fn deduplicate_labels(labels: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    labels
        .iter()
        .filter(|label| seen.insert(label.as_str()))
        .cloned()
        .collect()
}

/// Resolves a loaded label set against declared required signatures.
///
/// Each candidate is `(model identity, model name, declared labels, primary key)`.
/// Empty signatures never match; ties on the largest signature size are returned as
/// [`Error::AmbiguousModel`] with sorted candidate identities.
pub(crate) fn resolve_model_signature<'a, I>(
    labels: &[&str],
    candidates: I,
) -> Result<Option<ModelBinding>>
where
    I: IntoIterator<Item = SignatureCandidate<'a>>,
{
    let loaded: std::collections::BTreeSet<&str> = labels.iter().copied().collect();
    let mut best: Vec<SignatureCandidate<'a>> = Vec::new();
    let mut best_len = 0usize;

    for (model_id, name, declared, primary_key) in candidates {
        if declared.is_empty() {
            continue;
        }
        if !declared.iter().all(|label| loaded.contains(label.as_str())) {
            continue;
        }
        let signature_len = declared
            .iter()
            .map(String::as_str)
            .collect::<std::collections::BTreeSet<_>>()
            .len();
        if signature_len > best_len {
            best.clear();
            best_len = signature_len;
            best.push((model_id, name, declared, primary_key));
        } else if signature_len == best_len {
            best.push((model_id, name, declared, primary_key));
        }
    }

    // Entries that share an identity are one model; keep the first occurrence so a
    // duplicated document entry cannot turn a single candidate into a false tie.
    let mut seen_identities = std::collections::BTreeSet::new();
    best.retain(|candidate| seen_identities.insert(candidate.0.unwrap_or(candidate.1)));

    match best.len() {
        0 => Ok(None),
        1 => {
            let (model_id, name, declared, primary_key) = best.pop().expect("one candidate");
            Ok(Some(ModelBinding {
                model_id: model_id.map(str::to_string),
                name: name.to_string(),
                labels: declared.to_vec(),
                primary_key: primary_key.map(str::to_string),
            }))
        }
        _ => {
            let mut candidate_ids: Vec<String> = best
                .iter()
                .map(|(model_id, name, _, _)| (*model_id).unwrap_or(name).to_string())
                .collect();
            candidate_ids.sort();
            candidate_ids.dedup();
            let mut loaded_labels: Vec<String> =
                labels.iter().map(|label| (*label).to_string()).collect();
            loaded_labels.sort();
            loaded_labels.dedup();
            Err(Error::AmbiguousModel {
                labels: loaded_labels,
                candidates: candidate_ids,
            })
        }
    }
}

/// Central, thread-safe registry holding graph entity schemas and property metadata.
///
/// Entries are keyed by model identity such as `"package.module.User"` so two
/// models with the same class name from different modules remain separate.
/// [`SchemaRegistry::get_node`] and [`SchemaRegistry::get_relationship`] accept
/// either that identity or a bare class name; when a bare name matches several
/// registrations, the most recently registered one is returned.
#[derive(Debug, Default)]
pub struct SchemaRegistry {
    nodes: RwLock<BTreeMap<String, NodeSchema>>,
    relationships: RwLock<BTreeMap<String, RelationshipSchema>>,
    node_order: RwLock<BTreeMap<String, u64>>,
    relationship_order: RwLock<BTreeMap<String, u64>>,
    next_order: AtomicU64,
}

/// Formats a [`LiteralValue`] in plain English for conformance diagnostics (no `Debug` output).
fn format_literal_for_diagnostic(val: &LiteralValue) -> String {
    match val {
        LiteralValue::Null => "null".to_string(),
        LiteralValue::Bool(b) => format!("boolean {b}"),
        LiteralValue::Int64(i) => format!("integer {i}"),
        LiteralValue::Float64(f) => format!("float {f}"),
        LiteralValue::String(s) => format!(
            "the string \"{}\"",
            s.replace('\\', "\\\\").replace('"', "\\\"")
        ),
        LiteralValue::ParameterRef(p) => format!("parameter {p}"),
        LiteralValue::List(_) => format!("list {val}"),
        LiteralValue::Map(_) => format!("map {val}"),
        LiteralValue::Date(_)
        | LiteralValue::DateTime(_)
        | LiteralValue::LocalDateTime(_)
        | LiteralValue::Time(_)
        | LiteralValue::LocalTime(_)
        | LiteralValue::Duration(_)
        | LiteralValue::Point2D { .. }
        | LiteralValue::Point3D { .. } => format!("typed literal {val}"),
    }
}

/// Formats a list of labels in plain English for conformance diagnostics (no `Debug` brackets).
fn format_label_list(labels: &[String], empty: &str) -> String {
    if labels.is_empty() {
        empty.to_string()
    } else {
        labels.join(", ")
    }
}

impl SchemaRegistry {
    /// Constructs a new, empty schema registry.
    pub fn new() -> Self {
        Self {
            nodes: RwLock::new(BTreeMap::new()),
            relationships: RwLock::new(BTreeMap::new()),
            node_order: RwLock::new(BTreeMap::new()),
            relationship_order: RwLock::new(BTreeMap::new()),
            next_order: AtomicU64::new(0),
        }
    }

    fn next_registration_order(&self) -> u64 {
        self.next_order.fetch_add(1, Ordering::Relaxed)
    }

    fn node_key_in(
        nodes: &BTreeMap<String, NodeSchema>,
        order: &BTreeMap<String, u64>,
        model: &str,
    ) -> Option<String> {
        if nodes.contains_key(model) {
            return Some(model.to_string());
        }
        nodes
            .iter()
            .filter(|(_, schema)| schema.name == model)
            .max_by_key(|(identity, _)| order.get(*identity).copied().unwrap_or(0))
            .map(|(identity, _)| identity.clone())
    }

    fn relationship_key_in(
        rels: &BTreeMap<String, RelationshipSchema>,
        order: &BTreeMap<String, u64>,
        model: &str,
    ) -> Option<String> {
        if rels.contains_key(model) {
            return Some(model.to_string());
        }
        rels.iter()
            .filter(|(_, schema)| schema.name == model)
            .max_by_key(|(identity, _)| order.get(*identity).copied().unwrap_or(0))
            .map(|(identity, _)| identity.clone())
    }

    fn node_lookup_key(&self, model: &str) -> Option<String> {
        let nodes = self.nodes.read().ok()?;
        let order = self.node_order.read().ok()?;
        Self::node_key_in(&nodes, &order, model)
    }

    fn relationship_lookup_key(&self, model: &str) -> Option<String> {
        let rels = self.relationships.read().ok()?;
        let order = self.relationship_order.read().ok()?;
        Self::relationship_key_in(&rels, &order, model)
    }

    /// Registers a node schema keyed by its class name.
    ///
    /// Prefer [`SchemaRegistry::register_node_with_id`] when models from
    /// different modules may share a class name.
    ///
    /// # Errors
    /// Returns `Error::SchemaError` if the lock is poisoned or the schema
    /// declares more than one primary key field.
    pub fn register_node(&self, schema: NodeSchema) -> Result<()> {
        let model_id = schema.name.clone();
        self.register_node_with_id(model_id, schema)
    }

    /// Registers a node schema under a unique model identity.
    ///
    /// The primary key is derived from the field descriptors, so callers cannot
    /// supply a conflicting declaration.
    ///
    /// # Errors
    /// Returns `Error::SchemaError` if the lock is poisoned or the schema
    /// declares more than one primary key field.
    pub fn register_node_with_id(
        &self,
        model_id: impl Into<String>,
        mut schema: NodeSchema,
    ) -> Result<()> {
        schema.labels = deduplicate_labels(&schema.labels);
        schema.primary_key = schema.derived_primary_key()?;
        let model_id = model_id.into();
        let order = self.next_registration_order();
        let mut nodes = self
            .nodes
            .write()
            .map_err(|e| Error::SchemaError(format!("SchemaRegistry node lock poisoned: {e}")))?;
        let mut orders = self.node_order.write().map_err(|e| {
            Error::SchemaError(format!("SchemaRegistry node order lock poisoned: {e}"))
        })?;
        nodes.insert(model_id.clone(), schema);
        orders.insert(model_id, order);
        Ok(())
    }

    /// Adds declarative relationship navigation attributes to a registered node.
    ///
    /// The node is looked up by model identity or bare class name, and keeps its
    /// registration identity and order. This lets node models register their
    /// fields first and attach relationship declarations afterwards without
    /// widening the node registration signature.
    ///
    /// # Errors
    /// Returns `Error::SchemaError` if the node is not registered or the lock is
    /// poisoned.
    pub fn add_relationship_declarations(
        &self,
        model: &str,
        declarations: Vec<RelationshipDeclaration>,
    ) -> Result<()> {
        let key = self.node_lookup_key(model).ok_or_else(|| {
            Error::SchemaError(format!(
                "Cannot add relationship declarations: unknown node '{model}'"
            ))
        })?;
        let mut nodes = self
            .nodes
            .write()
            .map_err(|e| Error::SchemaError(format!("SchemaRegistry node lock poisoned: {e}")))?;
        let node = nodes.get_mut(&key).ok_or_else(|| {
            Error::SchemaError(format!(
                "Cannot add relationship declarations: unknown node '{model}'"
            ))
        })?;
        node.relationship_declarations.extend(declarations);
        Ok(())
    }

    /// Registers a relationship schema keyed by its class name.
    ///
    /// Prefer [`SchemaRegistry::register_relationship_with_id`] when models from
    /// different modules may share a class name.
    ///
    /// # Errors
    /// Returns `Error::SchemaError` if the lock is poisoned or the schema
    /// declares more than one primary key field.
    pub fn register_relationship(&self, schema: RelationshipSchema) -> Result<()> {
        let model_id = schema.name.clone();
        self.register_relationship_with_id(model_id, schema)
    }

    /// Registers a relationship schema under a unique model identity.
    ///
    /// # Errors
    /// Returns `Error::SchemaError` if the lock is poisoned or the schema
    /// declares more than one primary key field.
    pub fn register_relationship_with_id(
        &self,
        model_id: impl Into<String>,
        schema: RelationshipSchema,
    ) -> Result<()> {
        schema.derived_primary_key()?;
        let model_id = model_id.into();
        let order = self.next_registration_order();
        let mut rels = self.relationships.write().map_err(|e| {
            Error::SchemaError(format!("SchemaRegistry relationship lock poisoned: {e}"))
        })?;
        let mut orders = self.relationship_order.write().map_err(|e| {
            Error::SchemaError(format!(
                "SchemaRegistry relationship order lock poisoned: {e}"
            ))
        })?;
        rels.insert(model_id.clone(), schema);
        orders.insert(model_id, order);
        Ok(())
    }

    /// Retrieves a node schema by model identity or bare class name.
    ///
    /// An exact identity match wins. When `name` is a bare class name shared by
    /// several registrations, the most recently registered schema is returned.
    pub fn get_node(&self, name: &str) -> Option<NodeSchema> {
        let key = self.node_lookup_key(name)?;
        let nodes = self.nodes.read().ok()?;
        nodes.get(&key).cloned()
    }

    /// Retrieves a node schema by primary or secondary label (case-insensitive).
    ///
    /// If several registrations share a matching label, the most recently
    /// registered one is returned. This is a label lookup, not a model binding:
    /// it cannot distinguish models that declare overlapping multi-label
    /// signatures. Use [`SchemaRegistry::resolve_signature`] to bind a loaded
    /// label set to the most specific model deterministically.
    pub fn get_node_by_label(&self, label: &str) -> Option<NodeSchema> {
        let nodes = self.nodes.read().ok()?;
        let order = self.node_order.read().ok()?;
        nodes
            .iter()
            .filter(|(_, n)| n.labels.iter().any(|l| l.eq_ignore_ascii_case(label)))
            .max_by_key(|(identity, _)| order.get(*identity).copied().unwrap_or(0))
            .map(|(_, schema)| schema.clone())
    }

    /// Resolves a loaded label set to the model with the largest matching required signature.
    ///
    /// A model is a candidate when every declared label is present in `labels`; the
    /// candidate with the most declared labels wins. Signature matching is exact and
    /// case-sensitive. Models that declare no labels are not candidates. Registration
    /// and import order never affect the result.
    ///
    /// # Errors
    /// Returns [`Error::AmbiguousModel`] when two or more candidates tie on signature
    /// size, naming every sorted candidate identity. Returns `Ok(None)` when no model
    /// matches, which callers treat as an unmapped element.
    pub fn resolve_signature(&self, labels: &[&str]) -> Result<Option<ModelBinding>> {
        let nodes = self
            .nodes
            .read()
            .map_err(|e| Error::SchemaError(format!("SchemaRegistry node lock poisoned: {e}")))?;
        resolve_model_signature(
            labels,
            nodes.iter().map(|(model_id, schema)| {
                (
                    Some(model_id.as_str()),
                    schema.name.as_str(),
                    schema.labels.as_slice(),
                    schema.primary_key.as_deref(),
                )
            }),
        )
    }

    /// Retrieves a relationship schema by model identity or bare class name.
    ///
    /// An exact identity match wins. When `name` is a bare class name shared by
    /// several registrations, the most recently registered schema is returned.
    pub fn get_relationship(&self, name: &str) -> Option<RelationshipSchema> {
        let key = self.relationship_lookup_key(name)?;
        let rels = self.relationships.read().ok()?;
        rels.get(&key).cloned()
    }

    /// Retrieves a relationship schema by graph type name (case-insensitive).
    ///
    /// If several registrations share a matching type, the most recently
    /// registered one is returned.
    pub fn get_relationship_by_type(&self, type_name: &str) -> Option<RelationshipSchema> {
        let rels = self.relationships.read().ok()?;
        let order = self.relationship_order.read().ok()?;
        rels.iter()
            .filter(|(_, r)| r.type_name.eq_ignore_ascii_case(type_name))
            .max_by_key(|(identity, _)| order.get(*identity).copied().unwrap_or(0))
            .map(|(_, schema)| schema.clone())
    }

    /// Checks if a node schema is registered by identity or bare class name.
    pub fn has_node(&self, name: &str) -> bool {
        self.nodes
            .read()
            .map(|n| n.contains_key(name) || n.values().any(|schema| schema.name == name))
            .unwrap_or(false)
    }

    /// Checks if a relationship schema is registered by identity or bare class name.
    pub fn has_relationship(&self, name: &str) -> bool {
        self.relationships
            .read()
            .map(|r| r.contains_key(name) || r.values().any(|schema| schema.name == name))
            .unwrap_or(false)
    }

    /// Returns a snapshot of all registered node schemas.
    pub fn node_schemas(&self) -> Vec<NodeSchema> {
        self.nodes
            .read()
            .map(|n| n.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Returns a snapshot of all registered relationship schemas.
    pub fn relationship_schemas(&self) -> Vec<RelationshipSchema> {
        self.relationships
            .read()
            .map(|r| r.values().cloned().collect())
            .unwrap_or_default()
    }

    /// Returns `(model_id, NodeSchema)` entries sorted by registration order.
    pub fn ordered_node_schemas(&self) -> Vec<(String, NodeSchema)> {
        let Ok(nodes) = self.nodes.read() else {
            return Vec::new();
        };
        let Ok(orders) = self.node_order.read() else {
            return nodes.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        };
        let mut entries: Vec<(u64, String, NodeSchema)> = nodes
            .iter()
            .map(|(k, v)| (orders.get(k).copied().unwrap_or(0), k.clone(), v.clone()))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        entries
            .into_iter()
            .map(|(_, id, schema)| (id, schema))
            .collect()
    }

    /// Returns `(model_id, RelationshipSchema)` entries sorted by registration order.
    pub fn ordered_relationship_schemas(&self) -> Vec<(String, RelationshipSchema)> {
        let Ok(rels) = self.relationships.read() else {
            return Vec::new();
        };
        let Ok(orders) = self.relationship_order.read() else {
            return rels.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        };
        let mut entries: Vec<(u64, String, RelationshipSchema)> = rels
            .iter()
            .map(|(k, v)| (orders.get(k).copied().unwrap_or(0), k.clone(), v.clone()))
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        entries
            .into_iter()
            .map(|(_, id, schema)| (id, schema))
            .collect()
    }

    /// Returns the primary key property for a node or relationship model.
    ///
    /// `model` may be a unique model identity or a bare class name. The value is
    /// derived from the registered field descriptors.
    pub fn primary_key_for(&self, model: &str) -> Option<String> {
        {
            let nodes = self.nodes.read().ok()?;
            let order = self.node_order.read().ok()?;
            if let Some(key) = Self::node_key_in(&nodes, &order, model) {
                return nodes.get(&key)?.derived_primary_key().ok().flatten();
            }
        }
        let rels = self.relationships.read().ok()?;
        let order = self.relationship_order.read().ok()?;
        let key = Self::relationship_key_in(&rels, &order, model)?;
        rels.get(&key)?.derived_primary_key().ok().flatten()
    }

    /// Resolves the MERGE key properties for a node or relationship model.
    ///
    /// `model` may be a unique model identity or a bare class name. `supplied`
    /// lists the property names present on the instance and `defaulted` lists
    /// the subset that only carries a declared default. The primary key wins
    /// when supplied, then supplied unique fields, then every supplied
    /// non-defaulted property.
    pub fn merge_key_for(
        &self,
        model: &str,
        supplied: &[String],
        defaulted: &[String],
    ) -> Option<Vec<String>> {
        {
            let nodes = self.nodes.read().ok()?;
            let order = self.node_order.read().ok()?;
            if let Some(key) = Self::node_key_in(&nodes, &order, model) {
                return Some(nodes.get(&key)?.merge_key_fields(supplied, defaulted));
            }
        }
        let rels = self.relationships.read().ok()?;
        let order = self.relationship_order.read().ok()?;
        let key = Self::relationship_key_in(&rels, &order, model)?;
        Some(rels.get(&key)?.merge_key_fields(supplied, defaulted))
    }

    /// Clears all registered schemas from this registry.
    pub fn clear(&self) {
        if let Ok(mut nodes) = self.nodes.write() {
            nodes.clear();
        }
        if let Ok(mut orders) = self.node_order.write() {
            orders.clear();
        }
        if let Ok(mut rels) = self.relationships.write() {
            rels.clear();
        }
        if let Ok(mut orders) = self.relationship_order.write() {
            orders.clear();
        }
    }

    /// Removes a registered node schema by identity or bare class name, returning it if present.
    pub fn remove_node(&self, name: &str) -> Option<NodeSchema> {
        let mut nodes = self.nodes.write().ok()?;
        let mut orders = self.node_order.write().ok()?;
        let key = if nodes.contains_key(name) {
            Some(name.to_string())
        } else {
            nodes
                .iter()
                .filter(|(_, schema)| schema.name == name)
                .max_by_key(|(identity, _)| orders.get(*identity).copied().unwrap_or(0))
                .map(|(identity, _)| identity.clone())
        }?;
        orders.remove(&key);
        nodes.remove(&key)
    }

    /// Removes a registered relationship schema by identity or bare class name, returning it if present.
    pub fn remove_relationship(&self, name: &str) -> Option<RelationshipSchema> {
        let mut rels = self.relationships.write().ok()?;
        let mut orders = self.relationship_order.write().ok()?;
        let key = if rels.contains_key(name) {
            Some(name.to_string())
        } else {
            rels.iter()
                .filter(|(_, schema)| schema.name == name)
                .max_by_key(|(identity, _)| orders.get(*identity).copied().unwrap_or(0))
                .map(|(identity, _)| identity.clone())
        }?;
        orders.remove(&key);
        rels.remove(&key)
    }

    /// Returns the total count of registered schemas (nodes + relationships).
    pub fn len(&self) -> usize {
        let n = self.nodes.read().map(|m| m.len()).unwrap_or(0);
        let r = self.relationships.read().map(|m| m.len()).unwrap_or(0);
        n + r
    }

    /// Returns true if no node or relationship schemas are registered.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Captures a static clone snapshot of the registry's entire state.
    ///
    /// When every node (or relationship) class name is unique, snapshot keys
    /// stay the bare class names, so serialized output for single-module models
    /// is unchanged. As soon as a class name is registered more than once, all
    /// keys in that map become unique model identities so no entry is lost.
    pub fn snapshot(&self) -> SchemaSnapshot {
        let nodes = self.nodes.read().map(|m| m.clone()).unwrap_or_default();
        let relationships = self
            .relationships
            .read()
            .map(|m| m.clone())
            .unwrap_or_default();
        let nodes = if has_duplicate_node_names(&nodes) {
            nodes
        } else {
            nodes
                .into_values()
                .map(|schema| (schema.name.clone(), schema))
                .collect()
        };
        let relationships = if has_duplicate_relationship_names(&relationships) {
            relationships
        } else {
            relationships
                .into_values()
                .map(|schema| (schema.name.clone(), schema))
                .collect()
        };
        SchemaSnapshot {
            nodes,
            relationships,
        }
    }

    /// Restores or overwrites the registry with a previously captured snapshot.
    pub fn restore(&self, snapshot: SchemaSnapshot) -> Result<()> {
        let node_order: BTreeMap<String, u64> = snapshot
            .nodes
            .keys()
            .enumerate()
            .map(|(index, key)| (key.clone(), index as u64))
            .collect();
        let relationship_order: BTreeMap<String, u64> = snapshot
            .relationships
            .keys()
            .enumerate()
            .map(|(index, key)| (key.clone(), (index + node_order.len()) as u64))
            .collect();
        let next_order = (node_order.len() + relationship_order.len()) as u64;

        let mut nodes = self
            .nodes
            .write()
            .map_err(|e| Error::SchemaError(format!("SchemaRegistry node lock poisoned: {e}")))?;
        let mut rels = self.relationships.write().map_err(|e| {
            Error::SchemaError(format!("SchemaRegistry relationship lock poisoned: {e}"))
        })?;
        let mut node_orders = self.node_order.write().map_err(|e| {
            Error::SchemaError(format!("SchemaRegistry node order lock poisoned: {e}"))
        })?;
        let mut relationship_orders = self.relationship_order.write().map_err(|e| {
            Error::SchemaError(format!(
                "SchemaRegistry relationship order lock poisoned: {e}"
            ))
        })?;
        *nodes = snapshot.nodes;
        *rels = snapshot.relationships;
        *node_orders = node_order;
        *relationship_orders = relationship_order;
        self.next_order.store(next_order, Ordering::Relaxed);
        Ok(())
    }

    /// Serializes the entire registry state to a JSON string.
    #[cfg(feature = "serde")]
    #[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
    pub fn to_json(&self) -> Result<String> {
        let snap = self.snapshot();
        serde_json::to_string(&snap).map_err(|e| Error::SchemaError(e.to_string()))
    }

    /// Deserializes and restores the registry state from a JSON string.
    ///
    /// Snapshots written before `nullable_explicit` existed recorded every
    /// non-nullable field as `"nullable": false`, whether the user wrote
    /// `nullable=False` or (after inference) the annotation implied it. Treating
    /// those fields as explicit keeps their generated DDL byte-identical.
    #[cfg(feature = "serde")]
    #[cfg_attr(docsrs, doc(cfg(feature = "serde")))]
    pub fn from_json(&self, json_str: &str) -> Result<()> {
        let mut snap: SchemaSnapshot =
            serde_json::from_str(json_str).map_err(|e| Error::SchemaError(e.to_string()))?;
        for node in snap.nodes.values_mut() {
            for field in node.fields.values_mut() {
                normalize_restored_nullability(field);
            }
        }
        for rel in snap.relationships.values_mut() {
            for field in rel.fields.values_mut() {
                normalize_restored_nullability(field);
            }
        }
        self.restore(snap)
    }

    /// Generates openCypher constraint and index creation statements for all registered entities.
    pub fn generate_cypher_ddl(&self, include_type_constraints: bool) -> Result<Vec<String>> {
        let mut statements = Vec::new();
        for node in self.node_schemas() {
            statements.extend(crate::emitters::ddl::emit_cypher_node_ddl(
                &node,
                include_type_constraints,
            )?);
        }
        for rel in self.relationship_schemas() {
            statements.extend(crate::emitters::ddl::emit_cypher_rel_ddl(
                &rel,
                include_type_constraints,
            )?);
        }
        Ok(statements)
    }

    /// Generates openCypher DDL for a single node by model name or label.
    pub fn generate_node_cypher_ddl(
        &self,
        node_name: &str,
        include_type_constraints: bool,
    ) -> Result<Option<Vec<String>>> {
        let Some(node) = self
            .get_node(node_name)
            .or_else(|| self.get_node_by_label(node_name))
        else {
            return Ok(None);
        };
        Ok(Some(crate::emitters::ddl::emit_cypher_node_ddl(
            &node,
            include_type_constraints,
        )?))
    }

    /// Generates openCypher DDL for a single relationship by model name or type.
    pub fn generate_rel_cypher_ddl(
        &self,
        rel_name: &str,
        include_type_constraints: bool,
    ) -> Result<Option<Vec<String>>> {
        let Some(rel) = self
            .get_relationship(rel_name)
            .or_else(|| self.get_relationship_by_type(rel_name))
        else {
            return Ok(None);
        };
        Ok(Some(crate::emitters::ddl::emit_cypher_rel_ddl(
            &rel,
            include_type_constraints,
        )?))
    }

    /// Generates openCypher DROP statements for all registered entities.
    pub fn generate_cypher_drop_ddl(&self, include_type_constraints: bool) -> Result<Vec<String>> {
        let mut statements = Vec::new();
        for node in self.node_schemas() {
            statements.extend(crate::emitters::ddl::emit_cypher_drop_node_ddl(
                &node,
                include_type_constraints,
            )?);
        }
        for rel in self.relationship_schemas() {
            statements.extend(crate::emitters::ddl::emit_cypher_drop_rel_ddl(
                &rel,
                include_type_constraints,
            )?);
        }
        Ok(statements)
    }

    /// Generates openCypher DROP DDL for a single node by model name or label.
    pub fn generate_node_cypher_drop_ddl(
        &self,
        node_name: &str,
        include_type_constraints: bool,
    ) -> Result<Option<Vec<String>>> {
        let Some(node) = self
            .get_node(node_name)
            .or_else(|| self.get_node_by_label(node_name))
        else {
            return Ok(None);
        };
        Ok(Some(crate::emitters::ddl::emit_cypher_drop_node_ddl(
            &node,
            include_type_constraints,
        )?))
    }

    /// Generates openCypher DROP DDL for a single relationship by model name or type.
    pub fn generate_rel_cypher_drop_ddl(
        &self,
        rel_name: &str,
        include_type_constraints: bool,
    ) -> Result<Option<Vec<String>>> {
        let Some(rel) = self
            .get_relationship(rel_name)
            .or_else(|| self.get_relationship_by_type(rel_name))
        else {
            return Ok(None);
        };
        Ok(Some(crate::emitters::ddl::emit_cypher_drop_rel_ddl(
            &rel,
            include_type_constraints,
        )?))
    }

    /// Generates Memgraph DDL statements (constraints and indexes) for all registered entities.
    pub fn generate_memgraph_ddl(&self) -> Result<Vec<String>> {
        let mut statements = Vec::new();
        for node in self.node_schemas() {
            statements.extend(crate::emitters::ddl::emit_memgraph_node_ddl(&node)?);
        }
        for rel in self.relationship_schemas() {
            statements.extend(crate::emitters::ddl::emit_memgraph_rel_ddl(&rel)?);
        }
        Ok(statements)
    }

    /// Generates Memgraph DDL for a single node by model name or label.
    pub fn generate_node_memgraph_ddl(&self, node_name: &str) -> Result<Option<Vec<String>>> {
        let Some(node) = self
            .get_node(node_name)
            .or_else(|| self.get_node_by_label(node_name))
        else {
            return Ok(None);
        };
        Ok(Some(crate::emitters::ddl::emit_memgraph_node_ddl(&node)?))
    }

    /// Generates Memgraph DDL for a single relationship by model name or type.
    pub fn generate_rel_memgraph_ddl(&self, rel_name: &str) -> Result<Option<Vec<String>>> {
        let Some(rel) = self
            .get_relationship(rel_name)
            .or_else(|| self.get_relationship_by_type(rel_name))
        else {
            return Ok(None);
        };
        Ok(Some(crate::emitters::ddl::emit_memgraph_rel_ddl(&rel)?))
    }

    /// Generates Memgraph DROP statements for all registered entities.
    pub fn generate_memgraph_drop_ddl(&self) -> Result<Vec<String>> {
        let mut statements = Vec::new();
        for node in self.node_schemas() {
            statements.extend(crate::emitters::ddl::emit_memgraph_drop_node_ddl(&node)?);
        }
        for rel in self.relationship_schemas() {
            statements.extend(crate::emitters::ddl::emit_memgraph_drop_rel_ddl(&rel)?);
        }
        Ok(statements)
    }

    /// Generates Memgraph DROP DDL for a single node by model name or label.
    pub fn generate_node_memgraph_drop_ddl(&self, node_name: &str) -> Result<Option<Vec<String>>> {
        let Some(node) = self
            .get_node(node_name)
            .or_else(|| self.get_node_by_label(node_name))
        else {
            return Ok(None);
        };
        Ok(Some(crate::emitters::ddl::emit_memgraph_drop_node_ddl(
            &node,
        )?))
    }

    /// Generates Memgraph DROP DDL for a single relationship by model name or type.
    pub fn generate_rel_memgraph_drop_ddl(&self, rel_name: &str) -> Result<Option<Vec<String>>> {
        let Some(rel) = self
            .get_relationship(rel_name)
            .or_else(|| self.get_relationship_by_type(rel_name))
        else {
            return Ok(None);
        };
        Ok(Some(crate::emitters::ddl::emit_memgraph_drop_rel_ddl(
            &rel,
        )?))
    }

    /// Emits an ISO GQL `CREATE GRAPH TYPE <name> AS { ... }` definition for all registered entities.
    pub fn generate_gql_graph_type_ddl(&self, graph_type_name: &str) -> Result<String> {
        let nodes = self.node_schemas();
        let rels = self.relationship_schemas();
        let node_refs: Vec<&NodeSchema> = nodes.iter().collect();
        let rel_refs: Vec<&RelationshipSchema> = rels.iter().collect();
        crate::emitters::ddl::emit_gql_graph_type_ddl(graph_type_name, &node_refs, &rel_refs)
    }

    /// Filters registered node and relationship schemas by model name or label/type.
    pub fn filter_models<'a>(
        all_nodes: &'a [NodeSchema],
        all_rels: &'a [RelationshipSchema],
        model_names: Option<&[&str]>,
    ) -> (Vec<&'a NodeSchema>, Vec<&'a RelationshipSchema>) {
        let nodes: Vec<&NodeSchema> = if let Some(names) = model_names {
            all_nodes
                .iter()
                .filter(|n| {
                    names.contains(&n.name.as_str())
                        || names
                            .iter()
                            .any(|m| n.labels.iter().any(|l| l.eq_ignore_ascii_case(m)))
                })
                .collect()
        } else {
            all_nodes.iter().collect()
        };

        let rels: Vec<&RelationshipSchema> = if let Some(names) = model_names {
            all_rels
                .iter()
                .filter(|r| {
                    names.contains(&r.name.as_str())
                        || names.iter().any(|m| r.type_name.eq_ignore_ascii_case(m))
                })
                .collect()
        } else {
            all_rels.iter().collect()
        };

        (nodes, rels)
    }

    /// Emits an ISO GQL `CREATE GRAPH TYPE <name> AS { ... }` definition for specified model names or labels.
    pub fn generate_gql_graph_type_ddl_for(
        &self,
        graph_type_name: &str,
        model_names: &[&str],
    ) -> Result<String> {
        let all_nodes = self.node_schemas();
        let all_rels = self.relationship_schemas();
        let (filtered_nodes, filtered_rels) =
            Self::filter_models(&all_nodes, &all_rels, Some(model_names));
        crate::emitters::ddl::emit_gql_graph_type_ddl(
            graph_type_name,
            &filtered_nodes,
            &filtered_rels,
        )
    }

    /// Emits an experimental ISO GQL `ALTER CURRENT GRAPH TYPE ADD NODE TYPE` statement for a registered node.
    pub fn generate_gql_alter_node_ddl(&self, node_name: &str) -> Result<Option<String>> {
        let Some(node) = self
            .get_node(node_name)
            .or_else(|| self.get_node_by_label(node_name))
        else {
            return Ok(None);
        };
        Ok(Some(crate::emitters::ddl::emit_gql_alter_node_ddl(&node)?))
    }

    /// Emits an experimental ISO GQL `ALTER CURRENT GRAPH TYPE ADD RELATIONSHIP TYPE` statement for a registered relationship.
    pub fn generate_gql_alter_rel_ddl(
        &self,
        rel_name: &str,
        source_label: Option<&str>,
        target_label: Option<&str>,
    ) -> Result<Option<String>> {
        let Some(rel) = self
            .get_relationship(rel_name)
            .or_else(|| self.get_relationship_by_type(rel_name))
        else {
            return Ok(None);
        };
        Ok(Some(crate::emitters::ddl::emit_gql_alter_rel_ddl(
            &rel,
            source_label,
            target_label,
        )?))
    }

    /// Emits an ISO GQL `DROP GRAPH TYPE` statement.
    pub fn generate_gql_drop_graph_type_ddl(&self, graph_type_name: &str) -> Result<String> {
        crate::emitters::ddl::emit_gql_drop_graph_type_ddl(graph_type_name)
    }

    /// Emits a Neo4j Cypher 25 `ALTER CURRENT GRAPH TYPE SET { ... }` definition for all registered entities.
    pub fn generate_cypher25_graph_type_ddl(&self) -> Result<String> {
        let nodes = self.node_schemas();
        let rels = self.relationship_schemas();
        let node_refs: Vec<&NodeSchema> = nodes.iter().collect();
        let rel_refs: Vec<&RelationshipSchema> = rels.iter().collect();
        crate::emitters::ddl::emit_cypher25_graph_type_ddl(&node_refs, &rel_refs)
    }

    /// Emits a Neo4j Cypher 25 `ALTER CURRENT GRAPH TYPE SET { ... }` definition for specified model names or labels.
    pub fn generate_cypher25_graph_type_ddl_for(&self, model_names: &[&str]) -> Result<String> {
        let all_nodes = self.node_schemas();
        let all_rels = self.relationship_schemas();
        let (filtered_nodes, filtered_rels) =
            Self::filter_models(&all_nodes, &all_rels, Some(model_names));
        crate::emitters::ddl::emit_cypher25_graph_type_ddl(&filtered_nodes, &filtered_rels)
    }

    /// Emits a Neo4j Cypher 25 `ALTER CURRENT GRAPH TYPE SET {}` statement to reset the graph type.
    pub fn generate_cypher25_drop_graph_type_ddl(&self) -> String {
        crate::emitters::ddl::emit_cypher25_drop_graph_type_ddl()
    }

    /// Emits a SQL:2023 PGQ / DuckPGQ `CREATE PROPERTY GRAPH` statement for all registered entities.
    pub fn generate_pgq_ddl(&self, graph_name: &str) -> Result<String> {
        self.generate_pgq_ddl_with_dialect(graph_name, "postgres")
    }

    /// Emits a SQL:2023 PGQ / DuckPGQ `CREATE PROPERTY GRAPH` statement for all registered entities with dialect targeting.
    pub fn generate_pgq_ddl_with_dialect(&self, graph_name: &str, dialect: &str) -> Result<String> {
        let nodes = self.node_schemas();
        let rels = self.relationship_schemas();
        let node_refs: Vec<&NodeSchema> = nodes.iter().collect();
        let rel_refs: Vec<&RelationshipSchema> = rels.iter().collect();
        crate::emitters::ddl::emit_pgq_property_graph_ddl_with_dialect(
            graph_name, &node_refs, &rel_refs, dialect,
        )
    }

    /// Emits a SQL:2023 PGQ / DuckPGQ `CREATE PROPERTY GRAPH` statement for specified model names.
    ///
    /// Endpoint node schemas are added automatically for every selected
    /// relationship, so an edge requested on its own still references each
    /// endpoint node's real key column.
    pub fn generate_pgq_ddl_for(&self, graph_name: &str, model_names: &[&str]) -> Result<String> {
        self.generate_pgq_ddl_for_with_dialect(graph_name, model_names, "postgres")
    }

    /// Emits a SQL:2023 PGQ / DuckPGQ `CREATE PROPERTY GRAPH` statement for specified model names with dialect targeting.
    pub fn generate_pgq_ddl_for_with_dialect(
        &self,
        graph_name: &str,
        model_names: &[&str],
        dialect: &str,
    ) -> Result<String> {
        let all_nodes = self.node_schemas();
        let all_rels = self.relationship_schemas();
        let (mut filtered_nodes, filtered_rels) =
            Self::filter_models(&all_nodes, &all_rels, Some(model_names));
        Self::add_pgq_endpoint_nodes(&all_nodes, &filtered_rels, &mut filtered_nodes);
        crate::emitters::ddl::emit_pgq_property_graph_ddl_with_dialect(
            graph_name,
            &filtered_nodes,
            &filtered_rels,
            dialect,
        )
    }

    /// Emits relational table DDL (`CREATE TABLE IF NOT EXISTS`) for all registered entities.
    pub fn generate_table_ddl(&self, dialect: &str) -> Result<Vec<String>> {
        let nodes = self.node_schemas();
        let rels = self.relationship_schemas();
        let node_refs: Vec<&NodeSchema> = nodes.iter().collect();
        let rel_refs: Vec<&RelationshipSchema> = rels.iter().collect();
        crate::emitters::ddl::emit_table_ddl(&node_refs, &rel_refs, dialect)
    }

    /// Emits relational table DDL (`CREATE TABLE IF NOT EXISTS`) for specified model names.
    pub fn generate_table_ddl_for(
        &self,
        model_names: &[&str],
        dialect: &str,
    ) -> Result<Vec<String>> {
        let all_nodes = self.node_schemas();
        let all_rels = self.relationship_schemas();
        let (mut filtered_nodes, filtered_rels) =
            Self::filter_models(&all_nodes, &all_rels, Some(model_names));
        Self::add_pgq_endpoint_nodes(&all_nodes, &filtered_rels, &mut filtered_nodes);
        crate::emitters::ddl::emit_table_ddl(&filtered_nodes, &filtered_rels, dialect)
    }

    /// Emits full SQL/PGQ schema DDL in run order (tables, constraints, indexes, property graph).
    pub fn generate_pgq_schema_ddl(&self, graph_name: &str, dialect: &str) -> Result<Vec<String>> {
        let nodes = self.node_schemas();
        let rels = self.relationship_schemas();
        let node_refs: Vec<&NodeSchema> = nodes.iter().collect();
        let rel_refs: Vec<&RelationshipSchema> = rels.iter().collect();
        crate::emitters::ddl::emit_pgq_schema_ddl(graph_name, &node_refs, &rel_refs, dialect)
    }

    /// Emits full SQL/PGQ schema DDL for specified model names in run order.
    pub fn generate_pgq_schema_ddl_for(
        &self,
        graph_name: &str,
        model_names: &[&str],
        dialect: &str,
    ) -> Result<Vec<String>> {
        let all_nodes = self.node_schemas();
        let all_rels = self.relationship_schemas();
        let (mut filtered_nodes, filtered_rels) =
            Self::filter_models(&all_nodes, &all_rels, Some(model_names));
        Self::add_pgq_endpoint_nodes(&all_nodes, &filtered_rels, &mut filtered_nodes);
        crate::emitters::ddl::emit_pgq_schema_ddl(
            graph_name,
            &filtered_nodes,
            &filtered_rels,
            dialect,
        )
    }

    /// Adds the endpoint node schemas of `relationships` that are not already selected.
    fn add_pgq_endpoint_nodes<'a>(
        all_nodes: &'a [NodeSchema],
        relationships: &[&RelationshipSchema],
        selected: &mut Vec<&'a NodeSchema>,
    ) {
        for rel in relationships {
            for label in rel.source_labels.iter().chain(rel.target_labels.iter()) {
                let already = selected.iter().any(|node| {
                    node.labels.iter().any(|node_label| node_label == label) || &node.name == label
                });
                if already {
                    continue;
                }
                if let Some(node) = all_nodes.iter().find(|node| {
                    node.labels.iter().any(|node_label| node_label == label) || &node.name == label
                }) {
                    selected.push(node);
                }
            }
        }
    }

    /// Emits a SQL:2023 PGQ / DuckPGQ `DROP PROPERTY GRAPH` statement.
    pub fn generate_pgq_drop_ddl(&self, graph_name: &str) -> Result<String> {
        crate::emitters::ddl::emit_pgq_drop_property_graph_ddl(graph_name)
    }

    /// Emits a SQL:2023 PGQ / DuckPGQ `DROP PROPERTY GRAPH` statement with dialect targeting.
    pub fn generate_pgq_drop_ddl_with_dialect(
        &self,
        graph_name: &str,
        dialect: &str,
    ) -> Result<String> {
        crate::emitters::ddl::emit_pgq_drop_property_graph_ddl_with_dialect(graph_name, dialect)
    }

    /// Generates multi-dialect CREATE INDEX DDL statements for registered entities or specified models.
    pub fn generate_index_ddl(
        &self,
        dialect: &str,
        model_names: Option<&[&str]>,
    ) -> Result<Vec<String>> {
        self.generate_index_ddl_with_graph(dialect, model_names, None)
    }

    /// Generates multi-dialect CREATE INDEX DDL statements for registered entities or specified models with an optional graph name.
    pub fn generate_index_ddl_with_graph(
        &self,
        dialect: &str,
        model_names: Option<&[&str]>,
        graph_name: Option<&str>,
    ) -> Result<Vec<String>> {
        let all_nodes = self.node_schemas();
        let all_rels = self.relationship_schemas();
        let (nodes, rels) = Self::filter_models(&all_nodes, &all_rels, model_names);

        let mut stmts = Vec::new();
        for node in nodes {
            stmts.extend(crate::emitters::ddl::emit_node_index_ddl_with_graph(
                node, dialect, graph_name,
            )?);
        }
        for rel in rels {
            stmts.extend(crate::emitters::ddl::emit_rel_index_ddl_with_graph(
                rel, dialect, graph_name,
            )?);
        }
        Ok(stmts)
    }

    /// Generates multi-dialect CREATE CONSTRAINT DDL statements for registered entities or specified models.
    pub fn generate_constraint_ddl(
        &self,
        dialect: &str,
        model_names: Option<&[&str]>,
        include_type_constraints: bool,
    ) -> Result<Vec<String>> {
        self.generate_constraint_ddl_with_graph(
            dialect,
            model_names,
            include_type_constraints,
            None,
        )
    }

    /// Generates multi-dialect CREATE CONSTRAINT DDL statements for registered entities or specified models with an optional graph name.
    pub fn generate_constraint_ddl_with_graph(
        &self,
        dialect: &str,
        model_names: Option<&[&str]>,
        include_type_constraints: bool,
        graph_name: Option<&str>,
    ) -> Result<Vec<String>> {
        let all_nodes = self.node_schemas();
        let all_rels = self.relationship_schemas();
        let (nodes, rels) = Self::filter_models(&all_nodes, &all_rels, model_names);

        let mut stmts = Vec::new();
        for node in nodes {
            stmts.extend(crate::emitters::ddl::emit_node_constraint_ddl_with_graph(
                node,
                dialect,
                include_type_constraints,
                graph_name,
            )?);
        }
        for rel in rels {
            stmts.extend(crate::emitters::ddl::emit_rel_constraint_ddl_with_graph(
                rel,
                dialect,
                include_type_constraints,
                graph_name,
            )?);
        }
        Ok(stmts)
    }

    /// Generates multi-dialect DROP INDEX DDL statements for registered entities or specified models.
    pub fn generate_drop_index_ddl(
        &self,
        dialect: &str,
        model_names: Option<&[&str]>,
    ) -> Result<Vec<String>> {
        self.generate_drop_index_ddl_with_graph(dialect, model_names, None)
    }

    /// Generates multi-dialect DROP INDEX DDL statements for registered entities or specified models with an optional graph name.
    pub fn generate_drop_index_ddl_with_graph(
        &self,
        dialect: &str,
        model_names: Option<&[&str]>,
        graph_name: Option<&str>,
    ) -> Result<Vec<String>> {
        let all_nodes = self.node_schemas();
        let all_rels = self.relationship_schemas();
        let (nodes, rels) = Self::filter_models(&all_nodes, &all_rels, model_names);

        let mut stmts = Vec::new();
        for node in nodes {
            stmts.extend(crate::emitters::ddl::emit_node_drop_index_ddl_with_graph(
                node, dialect, graph_name,
            )?);
        }
        for rel in rels {
            stmts.extend(crate::emitters::ddl::emit_rel_drop_index_ddl_with_graph(
                rel, dialect, graph_name,
            )?);
        }
        Ok(stmts)
    }

    /// Generates multi-dialect DROP CONSTRAINT DDL statements for registered entities or specified models.
    pub fn generate_drop_constraint_ddl(
        &self,
        dialect: &str,
        model_names: Option<&[&str]>,
        include_type_constraints: bool,
    ) -> Result<Vec<String>> {
        self.generate_drop_constraint_ddl_with_graph(
            dialect,
            model_names,
            include_type_constraints,
            None,
        )
    }

    /// Generates multi-dialect DROP CONSTRAINT DDL statements for registered entities or specified models with an optional graph name.
    pub fn generate_drop_constraint_ddl_with_graph(
        &self,
        dialect: &str,
        model_names: Option<&[&str]>,
        include_type_constraints: bool,
        graph_name: Option<&str>,
    ) -> Result<Vec<String>> {
        let all_nodes = self.node_schemas();
        let all_rels = self.relationship_schemas();
        let (nodes, rels) = Self::filter_models(&all_nodes, &all_rels, model_names);

        let mut stmts = Vec::new();
        for node in nodes {
            stmts.extend(
                crate::emitters::ddl::emit_node_drop_constraint_ddl_with_graph(
                    node,
                    dialect,
                    include_type_constraints,
                    graph_name,
                )?,
            );
        }
        for rel in rels {
            stmts.extend(
                crate::emitters::ddl::emit_rel_drop_constraint_ddl_with_graph(
                    rel,
                    dialect,
                    include_type_constraints,
                    graph_name,
                )?,
            );
        }
        Ok(stmts)
    }

    /// Validates a query graph topology against the registered schemas in this registry.
    ///
    /// Validates:
    /// - Node labels are registered in the schema (with suggestions for typos).
    /// - Properties filtered on nodes are defined on the node schema and match declared types.
    /// - Relationship types are registered in the schema (with suggestions for typos).
    /// - Relationship endpoints connect compatible source and target node labels.
    /// - Directional consistency (warns if directed relationship is queried undirected).
    /// - Properties filtered on relationships match declared types.
    pub fn validate_topology(&self, topology: &GraphTopology) -> ConformanceReport {
        let mut report = ConformanceReport::new();

        if topology.version != 1 {
            report.add(ConformanceDiagnostic {
                severity: DiagnosticSeverity::Error,
                code: "UNSUPPORTED_TOPOLOGY_VERSION".to_string(),
                message: format!(
                    "Unsupported topology schema version: {}. Supported major versions: 1.",
                    topology.version
                ),
                entity_id: None,
                suggestion: Some("Ensure the topology payload has version: 1".to_string()),
            });
            return report;
        }

        let all_nodes = self.node_schemas();
        let all_rels = self.relationship_schemas();

        // If registry is completely empty, there are no schemas to validate against
        if all_nodes.is_empty() && all_rels.is_empty() {
            return report;
        }

        // 1. Validate Nodes
        for node in &topology.nodes {
            let mut recognized_schemas = Vec::new();

            for label in &node.labels {
                if let Some(ns) = self
                    .get_node(label)
                    .or_else(|| self.get_node_by_label(label))
                {
                    recognized_schemas.push(ns);
                } else if !all_nodes.is_empty() {
                    let known_labels: Vec<&str> = all_nodes
                        .iter()
                        .flat_map(|n| n.labels.iter().map(|s| s.as_str()))
                        .collect();
                    let suggestion = find_closest_match(label, known_labels, 3)
                        .map(|s| format!("Did you mean label '{s}'?"));
                    report.add(ConformanceDiagnostic {
                        severity: DiagnosticSeverity::Error,
                        code: "UNKNOWN_NODE_LABEL".to_string(),
                        message: format!(
                            "Node label '{label}' is not registered in SchemaRegistry"
                        ),
                        entity_id: Some(node.id.clone()),
                        suggestion,
                    });
                }
            }

            // Check properties on this node
            for (prop_name, lit_val) in &node.properties {
                if !recognized_schemas.is_empty() {
                    let mut found_field = false;
                    for ns in &recognized_schemas {
                        if let Some(field_desc) = ns.fields.get(prop_name) {
                            found_field = true;
                            if !field_desc.field_type.matches_literal(lit_val) {
                                report.add(ConformanceDiagnostic {
                                    severity: DiagnosticSeverity::Error,
                                    code: "PROPERTY_TYPE_MISMATCH".to_string(),
                                    message: format!(
                                        "Property '{}.{prop_name}' expects type {}, but received {}",
                                        ns.primary_label(),
                                        field_desc.field_type,
                                        format_literal_for_diagnostic(lit_val)
                                    ),
                                    entity_id: Some(node.id.clone()),
                                    suggestion: None,
                                });
                            }
                            break;
                        }
                    }

                    if !found_field {
                        let known_fields: Vec<&str> = recognized_schemas
                            .iter()
                            .flat_map(|ns| ns.fields.keys().map(|k| k.as_str()))
                            .collect();
                        let suggestion = find_closest_match(prop_name, known_fields, 2)
                            .map(|s| format!("Did you mean property '{s}'?"));
                        report.add(ConformanceDiagnostic {
                            severity: DiagnosticSeverity::Warning,
                            code: "UNDECLARED_PROPERTY".to_string(),
                            message: format!(
                                "Property '{prop_name}' is not declared on node entity with label(s) {}",
                                format_label_list(&node.labels, "(none)")
                            ),
                            entity_id: Some(node.id.clone()),
                            suggestion,
                        });
                    }
                }
            }
        }

        // 2. Validate Relationships
        for edge in &topology.edges {
            let src_node = topology.nodes.iter().find(|n| n.id == edge.source);
            let tgt_node = topology.nodes.iter().find(|n| n.id == edge.target);

            let src_labels = src_node.map(|n| n.labels.as_slice()).unwrap_or(&[]);
            let tgt_labels = tgt_node.map(|n| n.labels.as_slice()).unwrap_or(&[]);

            for rel_type in &edge.types {
                if rel_type.is_empty() {
                    continue; // Anonymous relationship pattern -[ ]->
                }

                if let Some(rs) = self
                    .get_relationship(rel_type)
                    .or_else(|| self.get_relationship_by_type(rel_type))
                {
                    // Check endpoints
                    let endpoints_ok = if edge.direction == Direction::Undirected {
                        rs.allows_endpoints(src_labels, tgt_labels)
                            || rs.allows_endpoints(tgt_labels, src_labels)
                    } else {
                        rs.allows_endpoints(src_labels, tgt_labels)
                    };

                    if !endpoints_ok && (!src_labels.is_empty() || !tgt_labels.is_empty()) {
                        report.add(ConformanceDiagnostic {
                            severity: DiagnosticSeverity::Error,
                            code: "INCOMPATIBLE_ENDPOINTS".to_string(),
                            message: format!(
                                "Relationship '{rel_type}' cannot connect source label(s) {} to target label(s) {}. Allowed source(s): {}, target(s): {}",
                                format_label_list(src_labels, "(none)"),
                                format_label_list(tgt_labels, "(none)"),
                                format_label_list(&rs.source_labels, "(any)"),
                                format_label_list(&rs.target_labels, "(any)")
                            ),
                            entity_id: Some(edge.id.clone()),
                            suggestion: None,
                        });
                    }

                    // Check direction
                    if rs.directed && edge.direction == Direction::Undirected {
                        report.add(ConformanceDiagnostic {
                            severity: DiagnosticSeverity::Warning,
                            code: "UNDIRECTED_TRAVERSAL".to_string(),
                            message: format!(
                                "Relationship '{rel_type}' is defined as directed in schema, but traversed undirected"
                            ),
                            entity_id: Some(edge.id.clone()),
                            suggestion: Some("Specify traversal direction (-> or <-)".to_string()),
                        });
                    }

                    // Check relationship properties
                    for (prop_name, lit_val) in &edge.properties {
                        if let Some(field_desc) = rs.fields.get(prop_name) {
                            if !field_desc.field_type.matches_literal(lit_val) {
                                report.add(ConformanceDiagnostic {
                                    severity: DiagnosticSeverity::Error,
                                    code: "PROPERTY_TYPE_MISMATCH".to_string(),
                                    message: format!(
                                        "Relationship property '{rel_type}.{prop_name}' expects type {}, but received {}",
                                        field_desc.field_type,
                                        format_literal_for_diagnostic(lit_val)
                                    ),
                                    entity_id: Some(edge.id.clone()),
                                    suggestion: None,
                                });
                            }
                        } else {
                            let known_fields: Vec<&str> =
                                rs.fields.keys().map(|k| k.as_str()).collect();
                            let suggestion = find_closest_match(prop_name, known_fields, 2)
                                .map(|s| format!("Did you mean property '{s}'?"));
                            report.add(ConformanceDiagnostic {
                                severity: DiagnosticSeverity::Warning,
                                code: "UNDECLARED_PROPERTY".to_string(),
                                message: format!(
                                    "Property '{prop_name}' is not declared on relationship '{rel_type}'"
                                ),
                                entity_id: Some(edge.id.clone()),
                                suggestion,
                            });
                        }
                    }
                } else if !all_rels.is_empty() {
                    let known_types: Vec<&str> =
                        all_rels.iter().map(|r| r.type_name.as_str()).collect();
                    let suggestion = find_closest_match(rel_type, known_types, 3)
                        .map(|s| format!("Did you mean relationship '{s}'?"));
                    report.add(ConformanceDiagnostic {
                        severity: DiagnosticSeverity::Error,
                        code: "UNKNOWN_RELATIONSHIP_TYPE".to_string(),
                        message: format!(
                            "Relationship type '{rel_type}' is not registered in SchemaRegistry"
                        ),
                        entity_id: Some(edge.id.clone()),
                        suggestion,
                    });
                }
            }
        }

        report
    }
}

/// Diagnostic severity for schema topology conformance checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub enum DiagnosticSeverity {
    /// Severe error causing query rejection.
    Error,
    /// Warning representing potential intent discrepancy or undeclared attribute.
    Warning,
    /// Informational note.
    Info,
}

impl DiagnosticSeverity {
    /// Canonical uppercase name.
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warning => "WARNING",
            Self::Info => "INFO",
        }
    }
}

impl fmt::Display for DiagnosticSeverity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_str())
    }
}

/// A single diagnostic finding produced during schema topology validation.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct ConformanceDiagnostic {
    /// Diagnostic severity.
    pub severity: DiagnosticSeverity,
    /// Diagnostic machine-readable error code.
    pub code: String,
    /// Human-readable diagnostic description.
    pub message: String,
    /// Identifier or variable of the offending entity (e.g. node or edge id/var).
    pub entity_id: Option<String>,
    /// Actionable suggestion if a typo or close match was identified.
    pub suggestion: Option<String>,
}

/// Aggregated report produced by validating a query topology against a schema registry.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct ConformanceReport {
    /// Whether the topology conforms to the schema (no Error-level diagnostics).
    pub is_valid: bool,
    /// List of diagnostic findings.
    pub diagnostics: Vec<ConformanceDiagnostic>,
}

impl Default for ConformanceReport {
    fn default() -> Self {
        Self::new()
    }
}

impl ConformanceReport {
    /// Creates a new valid, empty conformance report.
    pub fn new() -> Self {
        Self {
            is_valid: true,
            diagnostics: Vec::new(),
        }
    }

    /// Adds a diagnostic to this report. If severity is Error, marks is_valid as false.
    pub fn add(&mut self, diag: ConformanceDiagnostic) {
        if diag.severity == DiagnosticSeverity::Error {
            self.is_valid = false;
        }
        self.diagnostics.push(diag);
    }

    /// Returns a list of all error-level diagnostic messages.
    pub fn error_messages(&self) -> Vec<String> {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == DiagnosticSeverity::Error)
            .map(|d| {
                if let Some(s) = &d.suggestion {
                    format!("{} ({})", d.message, s)
                } else {
                    d.message.clone()
                }
            })
            .collect()
    }

    /// Returns a list of all warning-level diagnostic messages.
    pub fn warning_messages(&self) -> Vec<String> {
        self.diagnostics
            .iter()
            .filter(|d| d.severity == DiagnosticSeverity::Warning)
            .map(|d| {
                if let Some(s) = &d.suggestion {
                    format!("{} ({})", d.message, s)
                } else {
                    d.message.clone()
                }
            })
            .collect()
    }
}

/// Computes the Levenshtein distance between two strings (case-insensitive).
fn levenshtein(a: &str, b: &str) -> usize {
    let a_chars: Vec<char> = a.chars().collect();
    let b_chars: Vec<char> = b.chars().collect();
    let m = a_chars.len();
    let n = b_chars.len();
    let mut dp = vec![vec![0; n + 1]; m + 1];
    for (i, row) in dp.iter_mut().enumerate().take(m + 1) {
        row[0] = i;
    }
    for (j, val) in dp[0].iter_mut().enumerate().take(n + 1) {
        *val = j;
    }
    for i in 1..=m {
        for j in 1..=n {
            let cost = if a_chars[i - 1].eq_ignore_ascii_case(&b_chars[j - 1]) {
                0
            } else {
                1
            };
            dp[i][j] = (dp[i - 1][j] + 1)
                .min(dp[i][j - 1] + 1)
                .min(dp[i - 1][j - 1] + cost);
        }
    }
    dp[m][n]
}

/// Finds the closest matching string in candidates within max_dist edit distance.
fn find_closest_match<'a, I>(target: &str, candidates: I, max_dist: usize) -> Option<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let mut best: Option<(&'a str, usize)> = None;
    for cand in candidates {
        let dist = levenshtein(target, cand);
        if dist <= max_dist {
            match best {
                None => best = Some((cand, dist)),
                Some((_, best_dist)) if dist < best_dist => best = Some((cand, dist)),
                _ => {}
            }
        }
    }
    best.map(|(s, _)| s.to_string())
}

#[cfg(feature = "serde")]
fn normalize_restored_nullability(field: &mut FieldDescriptor) {
    if field.nullable_explicit.is_none()
        && !field.nullable
        && !field.primary_key
        && !field.nullable_inferred
    {
        field.nullable_explicit = Some(false);
    }
}

/// Point-in-time snapshot of all registered node and relationship schemas.
#[derive(Debug, Clone, PartialEq, Default)]
#[cfg_attr(feature = "serde", derive(Serialize, Deserialize))]
#[non_exhaustive]
pub struct SchemaSnapshot {
    /// Registered node schemas keyed by bare model name when names are unique,
    /// otherwise keyed by unique model identity.
    pub nodes: BTreeMap<String, NodeSchema>,
    /// Registered relationship schemas keyed by bare model name when names are
    /// unique, otherwise keyed by unique model identity.
    pub relationships: BTreeMap<String, RelationshipSchema>,
}

static GLOBAL_REGISTRY: OnceLock<SchemaRegistry> = OnceLock::new();

/// Returns a reference to the global thread-safe singleton schema registry.
pub fn global_schema_registry() -> &'static SchemaRegistry {
    GLOBAL_REGISTRY.get_or_init(SchemaRegistry::new)
}
