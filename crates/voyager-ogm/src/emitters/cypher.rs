//! openCypher & Cypher 25 Dialect Emitter.

use crate::ast::{
    AggregationFunc, AstNode, BinaryOp, Direction, ExecutionMode, LiteralValue,
    MapProjectionElement, NodeHandle, PaginationValue, PathMode, ProjectionItem, QueryAstArena,
    QueryClause, UnaryOp,
};
use crate::error::{Error, Result};
use crate::scope::{
    collect_bound_path_names, collect_expression_identifiers, projection_is_aggregation,
    projection_output_name,
};
use crate::visitor::{AstVisitor, ColumnMeta, CompiledQuery};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy)]
enum CypherAliasRule {
    /// GQL alias supported only in Cypher 25; rejected on `cypher` with `UnsupportedFeature`.
    Cypher25Only,
    /// GQL temporal alias supported only in Cypher 25; rejected on `cypher`, kept on `cypher_25`
    /// when called with arguments, and lowered to `zero_arg` when called with 0 arguments.
    Cypher25Temporal { zero_arg: &'static str },
    /// GQL alias lowered to `opencypher` on `cypher` and kept as written on `cypher_25`.
    OpenCypherRewrite { opencypher: &'static str },
    /// Alias normalized to `target` on both `cypher` and `cypher_25`.
    AlwaysRewrite { target: &'static str },
}

struct FunctionAliasEntry {
    name: &'static str,
    rule: CypherAliasRule,
}

/// Symmetric, table-driven GQL/Cypher function alias rules for the openCypher and Cypher 25 emitters.
const FUNCTION_ALIASES: &[FunctionAliasEntry] = &[
    FunctionAliasEntry {
        name: "ceiling",
        rule: CypherAliasRule::Cypher25Only,
    },
    FunctionAliasEntry {
        name: "ln",
        rule: CypherAliasRule::Cypher25Only,
    },
    FunctionAliasEntry {
        name: "duration_between",
        rule: CypherAliasRule::Cypher25Only,
    },
    FunctionAliasEntry {
        name: "collect_list",
        rule: CypherAliasRule::Cypher25Only,
    },
    FunctionAliasEntry {
        name: "percentile_cont",
        rule: CypherAliasRule::Cypher25Only,
    },
    FunctionAliasEntry {
        name: "percentile_disc",
        rule: CypherAliasRule::Cypher25Only,
    },
    FunctionAliasEntry {
        name: "stdev_samp",
        rule: CypherAliasRule::Cypher25Only,
    },
    FunctionAliasEntry {
        name: "stdev_pop",
        rule: CypherAliasRule::Cypher25Only,
    },
    // Neo4j 2026.04 defines 1- and 2-argument overloads for these four GQL temporal aliases
    // while 0-argument calls fail with Insufficient parameters.
    FunctionAliasEntry {
        name: "local_datetime",
        rule: CypherAliasRule::Cypher25Temporal {
            zero_arg: "localdatetime",
        },
    },
    FunctionAliasEntry {
        name: "local_time",
        rule: CypherAliasRule::Cypher25Temporal {
            zero_arg: "localtime",
        },
    },
    FunctionAliasEntry {
        name: "zoned_datetime",
        rule: CypherAliasRule::Cypher25Temporal {
            zero_arg: "datetime",
        },
    },
    FunctionAliasEntry {
        name: "zoned_time",
        rule: CypherAliasRule::Cypher25Temporal { zero_arg: "time" },
    },
    FunctionAliasEntry {
        name: "char_length",
        rule: CypherAliasRule::OpenCypherRewrite { opencypher: "size" },
    },
    FunctionAliasEntry {
        name: "character_length",
        rule: CypherAliasRule::OpenCypherRewrite { opencypher: "size" },
    },
    FunctionAliasEntry {
        name: "lower",
        rule: CypherAliasRule::OpenCypherRewrite {
            opencypher: "toLower",
        },
    },
    FunctionAliasEntry {
        name: "upper",
        rule: CypherAliasRule::OpenCypherRewrite {
            opencypher: "toUpper",
        },
    },
    FunctionAliasEntry {
        name: "path_length",
        rule: CypherAliasRule::OpenCypherRewrite {
            opencypher: "length",
        },
    },
    // `cardinality` was added in Neo4j 2026.07; Neo4j 2026.04 rejects it, so both dialects lower to `size`.
    FunctionAliasEntry {
        name: "cardinality",
        rule: CypherAliasRule::AlwaysRewrite { target: "size" },
    },
    FunctionAliasEntry {
        name: "distance",
        rule: CypherAliasRule::AlwaysRewrite {
            target: "point.distance",
        },
    },
    FunctionAliasEntry {
        name: "point.distance",
        rule: CypherAliasRule::AlwaysRewrite {
            target: "point.distance",
        },
    },
    FunctionAliasEntry {
        name: "point_distance",
        rule: CypherAliasRule::AlwaysRewrite {
            target: "point.distance",
        },
    },
];

fn resolve_cypher_function_name<'a>(
    name: &'a str,
    arg_count: usize,
    cypher_25: bool,
    dialect_name: &str,
) -> Result<&'a str> {
    let lower_name = name.to_ascii_lowercase();
    let Some(entry) = FUNCTION_ALIASES
        .iter()
        .find(|entry| entry.name == lower_name)
    else {
        return Ok(name);
    };

    match entry.rule {
        CypherAliasRule::Cypher25Only => {
            if !cypher_25 {
                return Err(Error::UnsupportedFeature {
                    dialect: dialect_name.to_string(),
                    feature: format!(
                        "the GQL function alias '{name}(...)' is Cypher 25 syntax; \
                         compile with dialect 'cypher_25'"
                    ),
                });
            }
            Ok(name)
        }
        CypherAliasRule::Cypher25Temporal { zero_arg } => {
            if !cypher_25 {
                return Err(Error::UnsupportedFeature {
                    dialect: dialect_name.to_string(),
                    feature: format!(
                        "the GQL function alias '{name}(...)' is Cypher 25 syntax; \
                         compile with dialect 'cypher_25'"
                    ),
                });
            }
            if arg_count == 0 {
                Ok(zero_arg)
            } else {
                Ok(name)
            }
        }
        CypherAliasRule::OpenCypherRewrite { opencypher } => {
            if cypher_25 {
                Ok(name)
            } else {
                Ok(opencypher)
            }
        }
        CypherAliasRule::AlwaysRewrite { target } => Ok(target),
    }
}

/// Returns whether an Apache AGE `IN` list literal can be inlined safely.
/// Inlining applies to an empty list `[]` (because AGE evaluates `null IN $p`
/// to `null` when `$p = []`, whereas `null IN []` is `false` so `NOT (x IN [])`
/// keeps rows with `x IS NULL`) and to lists that contain `null` and whose
/// non-null elements are strings, booleans, or integers within |value| < 2^53,
/// with no floats, nested lists, maps, or other literal kinds.
fn age_in_literal_list_needs_inline(items: &[LiteralValue]) -> bool {
    fn safe_member(value: &LiteralValue) -> bool {
        match value {
            LiteralValue::Null | LiteralValue::String(_) | LiteralValue::Bool(_) => true,
            LiteralValue::Int64(value) => value.unsigned_abs() < 9_007_199_254_740_992,
            _ => false,
        }
    }
    items.is_empty()
        || (items.iter().any(|item| matches!(item, LiteralValue::Null))
            && items.iter().all(safe_member))
}

/// Folds `replace(source, '', replacement)` to the result Neo4j returns.
///
/// Neo4j walks UTF-16 code units for the empty search: every BMP character is
/// separated by `replacement`, and a non-BMP character arrives as two
/// surrogate halves that the UTF-8 response renders as `?` each. An empty
/// replacement leaves the source unchanged, including non-BMP characters.
fn age_fold_replace_empty_search(source: &str, replacement: &str) -> String {
    if replacement.is_empty() {
        return source.to_string();
    }
    let mut folded = String::new();
    folded.push_str(replacement);
    for unit in source.encode_utf16() {
        match char::from_u32(u32::from(unit)) {
            Some(character) => folded.push(character),
            None => folded.push('?'),
        }
        folded.push_str(replacement);
    }
    folded
}

/// Folds an Apache AGE string function call when every argument is a literal.
///
/// Only exact literal arguments fold: `char_length`/`character_length`/`size`
/// accept one string literal (Unicode code point count) or `null`; `replace`
/// accepts three literals (all string literals fold when the search string is
/// empty, and any `null` argument folds to `null`). Returns `None` for every
/// other shape so standard emission is kept.
fn age_fold_constant_function_call(
    arena: &QueryAstArena,
    name: &str,
    arguments: &[NodeHandle],
) -> Result<Option<LiteralValue>> {
    if arguments.len() == 1
        && (name.eq_ignore_ascii_case("char_length")
            || name.eq_ignore_ascii_case("character_length")
            || name.eq_ignore_ascii_case("size"))
        && let AstNode::Literal(literal) = arena.get(arguments[0])?
    {
        return Ok(match literal {
            LiteralValue::String(text) => Some(LiteralValue::Int64(text.chars().count() as i64)),
            LiteralValue::Null => Some(LiteralValue::Null),
            _ => None,
        });
    }
    if arguments.len() != 3 || !name.eq_ignore_ascii_case("replace") {
        return Ok(None);
    }
    let mut literals = Vec::with_capacity(3);
    for &argument in arguments {
        match arena.get(argument)? {
            AstNode::Literal(literal) => literals.push(literal),
            _ => return Ok(None),
        }
    }
    // Fold only when every non-null argument is a string, so a type error that
    // Neo4j would raise (for example `replace(1, '', null)`) is left to the engine.
    if !literals
        .iter()
        .all(|literal| matches!(literal, LiteralValue::Null | LiteralValue::String(_)))
    {
        return Ok(None);
    }
    if literals
        .iter()
        .any(|literal| matches!(literal, LiteralValue::Null))
    {
        return Ok(Some(LiteralValue::Null));
    }
    if let (
        LiteralValue::String(source),
        LiteralValue::String(search),
        LiteralValue::String(replacement),
    ) = (literals[0], literals[1], literals[2])
        && search.is_empty()
    {
        return Ok(Some(LiteralValue::String(age_fold_replace_empty_search(
            source,
            replacement,
        ))));
    }
    Ok(None)
}

/// Returns true when `word` is a reserved word in Apache AGE's Cypher parser.
///
/// AGE accepts these identifiers when they are backtick-quoted, while Neo4j,
/// Memgraph and FalkorDB already accept them unquoted.
fn is_age_reserved_word(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "ACYCLIC"
            | "ALL"
            | "AND"
            | "ANY"
            | "AS"
            | "ASC"
            | "ASCENDING"
            | "BY"
            | "CALL"
            | "CASE"
            | "CONSTRAINT"
            | "CONTAINS"
            | "COUNT"
            | "CREATE"
            | "CYPHER"
            | "DELETE"
            | "DESC"
            | "DESCENDING"
            | "DETACH"
            | "DIFFERENT"
            | "DISTINCT"
            | "DROP"
            | "ELEMENTS"
            | "ELSE"
            | "END"
            | "ENDS"
            | "EXISTS"
            | "EXPLAIN"
            | "FALSE"
            | "FILTER"
            | "FINISH"
            | "FOR"
            | "FOREACH"
            | "GRAPH"
            | "IN"
            | "INDEX"
            | "IS"
            | "LABELED"
            | "LET"
            | "LIMIT"
            | "LOAD"
            | "MATCH"
            | "MERGE"
            | "NEXT"
            | "NODETACH"
            | "NONE"
            | "NOT"
            | "NULL"
            | "ON"
            | "OPTIONAL"
            | "OR"
            | "ORDER"
            | "PROFILE"
            | "REDUCE"
            | "RELATIONSHIPS"
            | "REMOVE"
            | "REPEATABLE"
            | "RETURN"
            | "SET"
            | "SHORTEST"
            | "SINGLE"
            | "SKIP"
            | "STARTS"
            | "THEN"
            | "TRANSACTIONS"
            | "TRUE"
            | "UNION"
            | "UNIQUE"
            | "UNWIND"
            | "USE"
            | "WHEN"
            | "WHERE"
            | "WITH"
            | "XOR"
            | "YIELD"
            | "SELECT"
            | "FROM"
            | "GROUP"
            | "HAVING"
            | "INSERT"
            | "UPDATE"
            | "TABLE"
            | "USER"
    )
}

/// Returns true when a literal contains a non-finite float at any depth.
fn literal_contains_non_finite(lit: &LiteralValue) -> bool {
    match lit {
        LiteralValue::Float64(value) => !value.is_finite(),
        LiteralValue::Point2D { x, y, .. } => !x.is_finite() || !y.is_finite(),
        LiteralValue::Point3D { x, y, z, .. } => !x.is_finite() || !y.is_finite() || !z.is_finite(),
        LiteralValue::List(items) => items.iter().any(literal_contains_non_finite),
        LiteralValue::Map(entries) => entries
            .iter()
            .any(|(_, value)| literal_contains_non_finite(value)),
        _ => false,
    }
}

/// Builds the openCypher `point({...})` map for a typed spatial literal.
fn point_param_map(srid: u32, x: f64, y: f64, z: Option<f64>) -> LiteralValue {
    let mut entries = Vec::with_capacity(4);
    if matches!(srid, 4326 | 4979) {
        entries.push(("latitude".to_string(), LiteralValue::Float64(y)));
        entries.push(("longitude".to_string(), LiteralValue::Float64(x)));
        if let Some(z) = z {
            entries.push(("height".to_string(), LiteralValue::Float64(z)));
        }
    } else {
        entries.push(("x".to_string(), LiteralValue::Float64(x)));
        entries.push(("y".to_string(), LiteralValue::Float64(y)));
        if let Some(z) = z {
            entries.push(("z".to_string(), LiteralValue::Float64(z)));
        }
    }
    LiteralValue::Map(entries)
}

/// Emits standardized, parameterized openCypher 9 and Cypher 25 query strings.
#[derive(Debug)]
pub struct CypherEmitter {
    param_counter: usize,
    parameters: HashMap<String, LiteralValue>,
    buffer: String,
    ignore_execution_mode: bool,
    node_params: HashMap<NodeHandle, String>,
    age_label_predicates: bool,
    age_aggregates: bool,
    age_where_pushed_predicates: bool,
    age_pattern_variables: HashMap<NodeHandle, String>,
    age_moved_pattern_predicates: HashSet<(NodeHandle, NodeHandle)>,
    age_pattern_variable_counter: usize,
    age_comprehension_variable_counter: usize,
    age_quote_reserved: bool,
    falkordb: bool,
    cypher_25: bool,
    dialect_name: &'static str,
    in_scope: Vec<String>,
    /// Output names of the projection being emitted, so a dotted alias can be
    /// quoted in its own WHERE/ORDER BY before it enters `in_scope`.
    projection_scope: Vec<String>,
    mutation_barrier: bool,
    last_filter_fallback: Option<FilterFallback>,
    preserve_state: bool,
    suppress_union_pagination: bool,
    inline_literal_names: bool,
    saw_literal: bool,
    /// True while rendering a UNION output column name only.
    ///
    /// The name-only render has no target dialect, so it must not apply a
    /// dialect guard; the real per-dialect emission does that with its own
    /// dialect name.
    name_only_render: bool,
    /// Folded Apache AGE constants already bound to a parameter name, so
    /// repeated folds of the same value share one literal parameter and stay
    /// the same expression in `DISTINCT` projection and `ORDER BY`.
    age_folded_parameters: Vec<(LiteralValue, String)>,
    /// Apache AGE inlined `IN` literal lists already emitted, so a repeated
    /// identical list reuses its literal parameters and stays the same
    /// expression in `DISTINCT` projection and `ORDER BY`.
    age_inlined_lists: Vec<(Vec<LiteralValue>, String)>,
}

/// How a `FILTER` that immediately follows a `WITH` is lowered.
#[derive(Debug, Clone)]
enum FilterFallback {
    /// Append `AND (<predicate>)` (or add the first `WHERE`) to the emitted `WITH`.
    Combine {
        insert_pos: usize,
        where_start: Option<usize>,
    },
    /// Emit a new `WITH <names> WHERE <predicate>` after an ordered/paged `WITH`.
    NewWith { names: Vec<String> },
}

/// The state a completed `WITH` leaves for the following clause.
struct WithEmitOutcome {
    in_scope_after: Vec<String>,
    filter_fallback: Option<FilterFallback>,
}

impl CypherEmitter {
    /// Creates a fresh Cypher emitter instance.
    pub fn new() -> Self {
        Self {
            param_counter: 0,
            parameters: HashMap::new(),
            buffer: String::with_capacity(256),
            ignore_execution_mode: false,
            node_params: HashMap::new(),
            age_label_predicates: false,
            age_aggregates: false,
            age_where_pushed_predicates: false,
            age_pattern_variables: HashMap::new(),
            age_moved_pattern_predicates: HashSet::new(),
            age_pattern_variable_counter: 0,
            age_comprehension_variable_counter: 0,
            age_quote_reserved: false,
            falkordb: false,
            cypher_25: false,
            dialect_name: "cypher",
            in_scope: Vec::new(),
            projection_scope: Vec::new(),
            mutation_barrier: false,
            last_filter_fallback: None,
            preserve_state: false,
            suppress_union_pagination: false,
            inline_literal_names: false,
            saw_literal: false,
            name_only_render: false,
            age_folded_parameters: Vec::new(),
            age_inlined_lists: Vec::new(),
        }
    }

    /// Emits the Cypher 25 forms of constructs that have a dedicated Cypher 25 spelling.
    ///
    /// Label predicates become `IS LABELED`, linear `LET` and `FILTER` clauses emit
    /// native `LET var = expr` and `FILTER pred`, path modes emit `ACYCLIC`,
    /// `DIFFERENT RELATIONSHIPS` (`trail`), and bounded `REPEATABLE ELEMENTS` (`walk`),
    /// and the GQL function aliases Neo4j 2026.04 accepts (`path_length`, `collect_list`,
    /// `duration_between`, `ceiling`, `ln`, `percentile_cont`, `percentile_disc`,
    /// `stdev_samp`, `stdev_pop`, `lower`, `upper`, `char_length`, `character_length`,
    /// and 1+-argument `local_datetime`/`local_time`/`zoned_datetime`/`zoned_time`)
    /// keep their GQL spelling. Zero-argument temporal calls are rewritten to
    /// `localdatetime()`/`localtime()`/`datetime()`/`time()` because Neo4j 2026.04
    /// defines only 1- and 2-argument overloads for the GQL names, and `cardinality`
    /// becomes `size` (added in Neo4j 2026.07).
    ///
    /// Emitted `cypher_25` statements assume a Cypher-25-default database (Neo4j
    /// 2026.02+ new databases) and need Neo4j 2026.04 or later (`IS LABELED`);
    /// callers targeting Cypher-5-default databases must prepend `CYPHER 25 `.
    pub fn for_cypher_25(mut self) -> Self {
        self.cypher_25 = true;
        self.dialect_name = "cypher_25";
        self
    }

    /// Overrides the dialect name used in [`Error::UnsupportedFeature`] messages.
    pub fn with_dialect_name(mut self, name: &'static str) -> Self {
        self.dialect_name = name;
        self
    }

    /// Configures the emitter to ignore execution mode prefixes (used by subqueries and outer wrappers like Apache AGE).
    pub fn without_execution_mode(mut self) -> Self {
        self.ignore_execution_mode = true;
        self
    }

    /// Leaves a whole-`UNION` `ORDER BY`/`SKIP`/`LIMIT` to the caller.
    ///
    /// Apache AGE applies that pagination on the outer PostgreSQL `SELECT`
    /// that wraps the `cypher()` call, so its inner Cypher text must omit it.
    pub(crate) fn without_union_pagination(mut self) -> Self {
        self.suppress_union_pagination = true;
        self
    }

    /// Renders label predicates in the form Apache AGE accepts.
    ///
    /// Apache AGE rejects `i:TextNode` in a `WHERE` clause, but accepts
    /// `label(i) = 'TextNode'` for both nodes and relationships.
    pub fn with_age_label_predicates(mut self) -> Self {
        self.age_label_predicates = true;
        self
    }

    /// Emits variables, property names and aliases that collide with an Apache
    /// AGE reserved word as backtick-quoted Cypher identifiers.
    pub fn with_age_identifier_quoting(mut self) -> Self {
        self.age_quote_reserved = true;
        self
    }

    fn ident_text(&self, ident: &str) -> String {
        if self.age_quote_reserved && is_age_reserved_word(ident) {
            format!("`{ident}`")
        } else {
            ident.to_string()
        }
    }

    fn emit_ident(&mut self, ident: &str) {
        let text = self.ident_text(ident);
        self.buffer.push_str(&text);
    }

    /// Emits a projection alias, backtick-quoting a delimited name such as
    /// `a.b` while leaving ordinary names and the AGE reserved-word rule intact.
    fn alias_text(&self, alias: &str) -> String {
        if self.age_quote_reserved && is_age_reserved_word(alias) {
            format!("`{alias}`")
        } else {
            crate::emitters::ddl::escape_cypher_ident(alias)
        }
    }

    fn emit_alias(&mut self, alias: &str) {
        let text = self.alias_text(alias);
        self.buffer.push_str(&text);
    }

    /// True when `name` is a dotted alias bound in the current or emitted
    /// projection scope, whose declaration is a delimited identifier.
    fn is_bound_dotted_alias(&self, name: &str) -> bool {
        name.contains('.')
            && (self.in_scope.iter().any(|bound| bound == name)
                || self.projection_scope.iter().any(|bound| bound == name))
    }

    fn emit_ident_list(&mut self, idents: &[String]) {
        for (index, ident) in idents.iter().enumerate() {
            if index > 0 {
                self.buffer.push_str(", ");
            }
            let text = self.alias_text(ident);
            self.buffer.push_str(&text);
        }
    }

    /// Emits a map key or map-projection property through the same identifier
    /// path a property name uses, so an Apache AGE reserved word is quoted exactly
    /// like the equivalent property name.
    fn emit_map_key(&mut self, key: &str) {
        self.emit_ident(key);
    }

    /// Keeps the emitter's in-scope list unique and ordered by first binding.
    fn bind_names(&mut self, names: impl IntoIterator<Item = String>) {
        for name in names {
            if !self.in_scope.contains(&name) {
                self.in_scope.push(name);
            }
        }
    }

    /// Replaces the in-scope list with the names a `WITH` projects.
    fn replace_scope(&mut self, names: Vec<String>) {
        let mut unique = Vec::new();
        for name in names {
            if !unique.contains(&name) {
                unique.push(name);
            }
        }
        self.in_scope = unique;
    }

    /// Applies a pending `FILTER` predicate to the clause it follows.
    fn emit_filter_after(&mut self, arena: &QueryAstArena, predicate: NodeHandle) -> Result<()> {
        match self.last_filter_fallback.take() {
            Some(FilterFallback::Combine {
                insert_pos,
                where_start,
            }) => {
                let tail = self.buffer.split_off(insert_pos);
                if let Some(where_start) = where_start {
                    self.buffer.push_str(") AND (");
                    self.emit_expression(arena, predicate, false)?;
                    self.buffer.push(')');
                    self.buffer.push_str(&tail);
                    self.buffer.insert(where_start, '(');
                } else {
                    self.buffer.push_str(" WHERE (");
                    self.emit_expression(arena, predicate, false)?;
                    self.buffer.push(')');
                    self.buffer.push_str(&tail);
                }
            }
            Some(FilterFallback::NewWith { names }) => {
                self.buffer.push_str(" WITH ");
                self.emit_ident_list(&names);
                self.buffer.push_str(" WHERE ");
                self.emit_expression(arena, predicate, false)?;
            }
            None => {
                self.buffer.push_str(" WITH * WHERE ");
                self.emit_expression(arena, predicate, false)?;
            }
        }
        Ok(())
    }

    /// Writes a `CALL { ... }` / `CALL (<vars>) { ... }` clause, including an
    /// optional `IN TRANSACTIONS [OF n ROWS]` suffix.
    fn emit_call_subquery(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let AstNode::CallSubquery {
            subquery,
            import_variables,
            in_transactions,
            batch_size,
        } = arena.get(handle)?
        else {
            return Err(Error::AstInvariantViolation(format!(
                "expected a CallSubquery clause, got {:?}",
                arena.get(handle)?
            )));
        };
        if let Some(size) = batch_size
            && *size > i64::MAX as u64
        {
            return Err(Error::InvalidClause(format!(
                "IN TRANSACTIONS batch size {size} does not fit in a signed 64-bit integer; use at most {}",
                i64::MAX
            )));
        }
        if self.falkordb && *in_transactions {
            return Err(Error::UnsupportedFeature {
                dialect: "falkordb".to_string(),
                feature: "CALL { ... } IN TRANSACTIONS (FalkorDB does not support batched sub-transactions)"
                    .to_string(),
            });
        }
        self.buffer.push_str("CALL ");
        if self.cypher_25 {
            self.buffer.push('(');
            self.emit_ident_list(import_variables);
            self.buffer.push_str(") {");
            let start = self.buffer.len();
            self.emit_subquery_body(arena, *subquery)?;
            let body = self.buffer.split_off(start);
            self.buffer.push(' ');
            self.buffer.push_str(body.trim_start());
            self.buffer.push_str(" }");
        } else {
            self.buffer.push('{');
            self.emit_legacy_call_subquery_body(arena, *subquery, import_variables)?;
            self.buffer.push_str(" }");
        }
        if *in_transactions {
            self.buffer.push_str(" IN TRANSACTIONS");
            if let Some(batch_size) = batch_size {
                self.buffer.push_str(&format!(" OF {batch_size} ROWS"));
            }
        }
        Ok(())
    }

    /// Creates a nested emitter with the same dialect and generated-parameter state.
    ///
    /// `preserve_state` is set so the nested `visit_query` does not reset the
    /// shared `param_counter` to zero and the body continues the enclosing
    /// query's generated `$__v<n>` numbering. The enclosing parameter map is
    /// copied in so a value produced inside the body can never overwrite an
    /// outer literal that happened to get the same name.
    fn nested_subquery_emitter(&self) -> CypherEmitter {
        let mut nested = CypherEmitter::new().without_execution_mode();
        nested.age_label_predicates = self.age_label_predicates;
        nested.age_aggregates = self.age_aggregates;
        nested.age_where_pushed_predicates = self.age_where_pushed_predicates;
        nested.age_pattern_variable_counter = self.age_pattern_variable_counter;
        nested.age_comprehension_variable_counter = self.age_comprehension_variable_counter;
        nested.falkordb = self.falkordb;
        nested.cypher_25 = self.cypher_25;
        nested.dialect_name = self.dialect_name;
        nested.name_only_render = self.name_only_render;
        nested.param_counter = self.param_counter;
        nested.parameters = self.parameters.clone();
        nested.preserve_state = true;
        nested
    }

    /// Writes the body of an openCypher `CALL { ... }` clause.
    ///
    /// The legacy form imports variables with a `WITH` inside the subquery. A
    /// `UNION` body needs that `WITH` in *each* branch, so the branches are
    /// emitted separately instead of delegating the whole union to one nested
    /// emitter.
    fn emit_legacy_call_subquery_body(
        &mut self,
        arena: &QueryAstArena,
        subquery: NodeHandle,
        import_variables: &[String],
    ) -> Result<()> {
        if let AstNode::UnionStatement {
            queries,
            all,
            order_by,
            skip,
            limit,
            ..
        } = arena.get(subquery)?
        {
            if !order_by.is_empty() || skip.is_some() || limit.is_some() {
                return Err(Error::UnsupportedFeature {
                    dialect: self.dialect_name.to_string(),
                    feature: "a whole-UNION ORDER BY/SKIP/LIMIT inside `CALL { ... }`; apply the ordering and pagination to the outer query instead"
                        .to_string(),
                });
            }
            let mut branches = Vec::with_capacity(queries.len());
            for &branch in queries {
                let mut nested = self.nested_subquery_emitter();
                let start = self.buffer.len();
                if !import_variables.is_empty() {
                    self.buffer.push_str("WITH ");
                    self.emit_ident_list(import_variables);
                    self.buffer.push(' ');
                }
                let compiled = nested.visit_query(arena, branch)?;
                self.param_counter = nested.param_counter;
                self.age_pattern_variable_counter = nested.age_pattern_variable_counter;
                self.age_comprehension_variable_counter = nested.age_comprehension_variable_counter;
                self.buffer.push_str(compiled.statement.trim());
                branches.push(self.buffer.split_off(start));
                self.parameters.extend(compiled.parameters);
            }
            self.buffer.push(' ');
            self.buffer
                .push_str(&branches.join(if *all { " UNION ALL " } else { " UNION " }));
            return Ok(());
        }
        self.buffer.push(' ');
        if !import_variables.is_empty() {
            self.buffer.push_str("WITH ");
            self.emit_ident_list(import_variables);
            self.buffer.push(' ');
        }
        let start = self.buffer.len();
        self.emit_subquery_body(arena, subquery)?;
        let body = self.buffer.split_off(start);
        self.buffer.push_str(body.trim_start());
        Ok(())
    }

    /// Binds the names a `CALL` subquery body returns into the emitter scope.
    ///
    /// A unit subquery binds nothing. A union body uses the first branch's
    /// RETURN columns, which scope validation already requires every branch to
    /// match.
    fn bind_call_subquery_outputs(
        &mut self,
        arena: &QueryAstArena,
        subquery: NodeHandle,
    ) -> Result<()> {
        let output_query = match arena.get(subquery)? {
            AstNode::UnionStatement { queries, .. } => queries.first().copied(),
            AstNode::QueryStatement { .. } => Some(subquery),
            _ => None,
        };
        let Some(output_query) = output_query else {
            return Ok(());
        };
        let Some(return_clause) = arena.get(output_query)?.query_return_clause() else {
            return Ok(());
        };
        let AstNode::ReturnClause { projections, .. } = arena.get(return_clause)? else {
            return Ok(());
        };
        let names: Vec<String> = projections
            .iter()
            .filter_map(|projection| projection_output_name(arena, projection))
            .collect();
        self.bind_names(names);
        Ok(())
    }

    /// Writes a `CALL <namespace>.<procedure>(<args>) [YIELD ...]` clause.
    ///
    /// Names, arguments and yield entries are validated by
    /// [`validate_query_identifiers`] before this runs, so nothing unvalidated
    /// reaches the statement text.
    fn emit_procedure_call(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let AstNode::ProcedureCall {
            namespace,
            procedure,
            arguments,
            yield_items,
            ..
        } = arena.get(handle)?
        else {
            return Err(Error::AstInvariantViolation(format!(
                "expected a ProcedureCall clause, got {:?}",
                arena.get(handle)?
            )));
        };
        self.buffer.push_str("CALL ");
        if let Some(namespace) = namespace {
            self.buffer.push_str(namespace);
            self.buffer.push('.');
        }
        self.buffer.push_str(procedure);
        self.buffer.push('(');
        for (index, &argument) in arguments.iter().enumerate() {
            if index > 0 {
                self.buffer.push_str(", ");
            }
            self.emit_expression(arena, argument, false)?;
        }
        self.buffer.push(')');
        if !yield_items.is_empty() {
            self.buffer.push_str(" YIELD ");
            self.buffer.push_str(&yield_items.join(", "));
        }
        Ok(())
    }

    /// Separates a read clause from a preceding mutation with an explicit `WITH`.
    fn emit_read_barrier(&mut self) {
        if !self.mutation_barrier {
            return;
        }
        self.buffer.push_str(" WITH ");
        if self.in_scope.is_empty() {
            self.buffer.push_str("1 AS __voyager_barrier");
        } else {
            let names = self.in_scope.clone();
            self.emit_ident_list(&names);
        }
        self.mutation_barrier = false;
    }

    /// Binds the variables a `MATCH` path introduces into the in-scope list.
    fn bind_match_names(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let names = collect_bound_path_names(arena, handle)?;
        self.bind_names(names);
        Ok(())
    }

    /// Binds the variables a `CREATE` or `MERGE` pattern introduces.
    fn bind_mutation_names(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        match arena.get(handle)? {
            AstNode::CreateClause { paths } => {
                let mut names = Vec::new();
                for &path in paths {
                    names.extend(collect_bound_path_names(arena, path)?);
                }
                self.bind_names(names);
            }
            AstNode::MergeClause { path, .. } => {
                let names = collect_bound_path_names(arena, *path)?;
                self.bind_names(names);
            }
            _ => {}
        }
        Ok(())
    }

    fn emit_non_finite_float(&mut self, value: f64) {
        if self.dialect_name == "age" {
            let token = if value.is_nan() {
                "NaN"
            } else if value.is_sign_negative() {
                "-Infinity"
            } else {
                "Infinity"
            };
            self.buffer.push_str("toFloat('");
            self.buffer.push_str(token);
            self.buffer.push_str("')");
        } else {
            // Neo4j, Memgraph and FalkorDB all evaluate float division by zero
            // to the IEEE non-finite value; Memgraph's toFloat() returns null.
            self.buffer
                .push_str(match (value.is_nan(), value.is_sign_negative()) {
                    (true, _) => "0.0/0.0",
                    (false, true) => "-1.0/0.0",
                    (false, false) => "1.0/0.0",
                });
        }
    }

    /// Returns the JSON-safe parameter value the engine should receive for a
    /// typed literal, or `None` for every other literal kind.
    ///
    /// Temporal values travel as ISO-8601 strings. Spatial values travel as the
    /// same map openCypher `point({...})` accepts. The dialect guards reject a
    /// typed literal only where the live engine refuses that constructor.
    fn typed_literal_param_value(&self, lit: &LiteralValue) -> Result<Option<LiteralValue>> {
        let unsupported = |kind: &str| {
            Err(Error::UnsupportedFeature {
                dialect: self.dialect_name.to_string(),
                feature: format!("{kind} literal"),
            })
        };
        if self.dialect_name == "age" || self.falkordb {
            // Apache AGE and FalkorDB have no temporal constructors (and
            // FalkorDB's save/bulk path stores strings), so bind the ISO text
            // as a plain parameter exactly like the pre-typed-literal
            // behaviour. Points still have no constructor at all and are
            // refused, except for FalkorDB's WGS-84 2D map.
            match lit {
                LiteralValue::Date(value)
                | LiteralValue::DateTime(value)
                | LiteralValue::LocalDateTime(value)
                | LiteralValue::Time(value)
                | LiteralValue::LocalTime(value)
                | LiteralValue::Duration(value) => {
                    return Ok(Some(LiteralValue::String(value.clone())));
                }
                LiteralValue::Point2D { .. } | LiteralValue::Point3D { .. }
                    if self.dialect_name == "age" =>
                {
                    return unsupported("Point");
                }
                _ => {}
            }
        }
        match lit {
            LiteralValue::Date(value)
            | LiteralValue::LocalDateTime(value)
            | LiteralValue::LocalTime(value)
            | LiteralValue::Duration(value) => Ok(Some(LiteralValue::String(value.clone()))),
            LiteralValue::DateTime(value) => {
                // Neo4j/Memgraph reject a UTC offset with a seconds component
                // or beyond +/-18:00; bind the same instant in UTC instead.
                if !self.falkordb
                    && crate::ast::iso_time_offset_seconds(value)
                        .is_some_and(|o| o % 60 != 0 || o.abs() > 18 * 3_600)
                {
                    let text = crate::ast::normalise_iso_datetime_to_utc(value).ok_or_else(|| {
                        Error::InvalidClause(format!(
                            "Invalid date-time literal '{value}': expected ISO-8601 'YYYY-MM-DDTHH:MM:SS[.fff](Z|+HH:MM|-HH:MM)'"
                        ))
                    })?;
                    return Ok(Some(LiteralValue::String(text)));
                }
                Ok(Some(LiteralValue::String(value.clone())))
            }
            LiteralValue::Time(value) => {
                if !self.falkordb
                    && crate::ast::iso_time_offset_seconds(value)
                        .is_some_and(|o| o % 60 != 0 || o.abs() > 18 * 3_600)
                {
                    return Err(Error::InvalidClause(format!(
                        "Time literal '{value}' uses a UTC offset with a seconds component or beyond +/-18:00; bind a local time or an offset with whole minutes"
                    )));
                }
                Ok(Some(LiteralValue::String(value.clone())))
            }
            LiteralValue::Point2D { srid, x, y } => {
                if self.falkordb && *srid != 4326 {
                    return unsupported("Cartesian or non-WGS-84 2D Point");
                }
                Ok(Some(point_param_map(*srid, *x, *y, None)))
            }
            LiteralValue::Point3D { srid, x, y, z } => {
                if self.falkordb {
                    return unsupported("3D Point");
                }
                Ok(Some(point_param_map(*srid, *x, *y, Some(*z))))
            }
            _ => Ok(None),
        }
    }

    /// Returns the constructor for a typed literal, or `None` when the dialect
    /// has no such type and the value must bind as a plain ISO string.
    fn typed_literal_constructor(&self, lit: &LiteralValue) -> Option<&'static str> {
        let must_bind_as_string = match lit {
            LiteralValue::Date(_)
            | LiteralValue::DateTime(_)
            | LiteralValue::LocalDateTime(_)
            | LiteralValue::Time(_)
            | LiteralValue::LocalTime(_)
            | LiteralValue::Duration(_) => self.dialect_name == "age" || self.falkordb,
            _ => false,
        };
        if must_bind_as_string {
            return None;
        }
        match lit {
            LiteralValue::Date(_) => Some("date"),
            LiteralValue::DateTime(_) => Some("datetime"),
            LiteralValue::LocalDateTime(_) => Some("localdatetime"),
            LiteralValue::Time(_) => Some("time"),
            LiteralValue::LocalTime(_) => Some("localtime"),
            LiteralValue::Duration(_) => Some("duration"),
            LiteralValue::Point2D { .. } | LiteralValue::Point3D { .. } => Some("point"),
            _ => None,
        }
    }

    /// Emits a typed literal as its constructor applied to one bound parameter.
    ///
    /// A dialect without a matching type binds the value as a plain parameter
    /// (the historical behaviour) instead of emitting an unknown constructor.
    fn emit_typed_literal(&mut self, lit: &LiteralValue) -> Result<bool> {
        let Some(mut value) = self.typed_literal_param_value(lit)? else {
            return Ok(false);
        };
        let constructor = self.typed_literal_constructor(lit);
        if constructor == Some("duration")
            && let LiteralValue::String(text) = &value
        {
            // Memgraph rejects a leading `-P` inside `duration()`; Neo4j accepts
            // both spellings, so give the constructor the per-component form.
            // FalkorDB and Apache AGE emit no constructor and keep the original
            // ISO text (see `typed_literal_constructor`).
            if let Some(rewritten) = crate::ast::iso_duration_to_per_component(text) {
                value = LiteralValue::String(rewritten);
            }
        }
        let param_name = crate::emitters::generated_param_name(self.param_counter);
        self.param_counter += 1;
        if let Some(constructor) = constructor {
            self.buffer.push_str(constructor);
            self.buffer.push_str("($");
            self.buffer.push_str(&param_name);
            self.buffer.push(')');
        } else {
            self.buffer.push('$');
            self.buffer.push_str(&param_name);
        }
        self.parameters.insert(param_name, value);
        Ok(true)
    }

    fn emit_inline_literal(&mut self, lit: &LiteralValue) -> Result<()> {
        match lit {
            LiteralValue::List(items) => {
                self.buffer.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_inline_literal(item)?;
                }
                self.buffer.push(']');
            }
            LiteralValue::Map(entries) => {
                self.buffer.push('{');
                for (index, (key, value)) in entries.iter().enumerate() {
                    if index > 0 {
                        self.buffer.push_str(", ");
                    }
                    // A map key is written into the statement text, so it must
                    // pass the same identifier rule as every other map key; a
                    // key such as `$$) ; ...` would otherwise close an Apache
                    // AGE `$$` body before its time.
                    crate::emitters::validate_map_key("map key", key)?;
                    self.buffer.push('`');
                    self.buffer.push_str(&key.replace('`', "``"));
                    self.buffer.push_str("`: ");
                    self.emit_inline_literal(value)?;
                }
                self.buffer.push('}');
            }
            LiteralValue::Float64(value) if !value.is_finite() => {
                self.emit_non_finite_float(*value);
            }
            other => {
                let value = self
                    .typed_literal_param_value(other)?
                    .unwrap_or_else(|| other.clone());
                let param_name = crate::emitters::generated_param_name(self.param_counter);
                self.param_counter += 1;
                self.buffer.push('$');
                self.buffer.push_str(&param_name);
                self.parameters.insert(param_name, value);
            }
        }
        Ok(())
    }

    /// Emits the right operand of an Apache AGE `IN` predicate, inlining a
    /// literal list that contains null and safe scalar members so AGE evaluates
    /// null three-valued logic like a literal list.
    fn emit_age_in_operand(&mut self, arena: &QueryAstArena, right: NodeHandle) -> Result<bool> {
        if let AstNode::Literal(LiteralValue::List(items)) = arena.get(right)?
            && age_in_literal_list_needs_inline(items)
        {
            if let Some((_, rendered)) = self
                .age_inlined_lists
                .iter()
                .find(|(value, _)| value == items)
            {
                self.buffer.push_str(rendered);
                return Ok(true);
            }
            let start = self.buffer.len();
            self.emit_inline_literal(&LiteralValue::List(items.clone()))?;
            let rendered = self.buffer[start..].to_string();
            self.age_inlined_lists.push((items.clone(), rendered));
            return Ok(true);
        }
        Ok(false)
    }

    /// Enables Apache AGE aggregate null parity (emits `coalesce(sum(...), 0)` for SUM).
    pub fn with_age_aggregates(mut self) -> Self {
        self.age_aggregates = true;
        self
    }

    /// Emits every inline `{prop: val}` map on a `MATCH` or `OPTIONAL MATCH` node or
    /// edge pattern as `WHERE var.prop = val` equality conjuncts on that same clause.
    ///
    /// Apache AGE evaluates pattern property maps as agtype containment (`@>`),
    /// which differs from `=` for list and map values. A pattern without a variable
    /// gets a fresh variable so the equality can name it. A value that is not a
    /// literal, parameter, variable or property access is parenthesised so operator
    /// precedence cannot change the equality.
    ///
    /// `CREATE` and `MERGE` keep their inline maps. On a quantified (variable-length)
    /// edge the map filters every relationship in the path, so it becomes one
    /// `size([x IN r WHERE x.k = v AND ...]) = size(r)` conjunct for that edge instead
    /// of a scalar `r.k = v`, with a fresh comprehension variable.
    pub fn with_age_where_pushed_predicates(mut self) -> Self {
        self.age_where_pushed_predicates = true;
        self
    }

    /// Restricts emission to the Cypher subset FalkorDB accepts.
    ///
    /// FalkorDB implements openCypher 9 but not the Cypher 5 existential
    /// subquery block (`EXISTS { MATCH ... }`), so those constructs fail at
    /// compile time with a clear [`Error::UnsupportedFeature`] instead of
    /// producing a statement the server rejects.
    pub fn for_falkordb(mut self) -> Self {
        self.falkordb = true;
        self.dialect_name = "falkordb";
        self
    }

    fn emit_pattern_predicate(
        &mut self,
        arena: &QueryAstArena,
        pred_handle: NodeHandle,
    ) -> Result<()> {
        let pred_node = arena.get(pred_handle)?;
        if let AstNode::BinaryExpression {
            left,
            op: BinaryOp::Eq,
            right,
        } = pred_node
        {
            let left_node = arena.get(*left)?;
            let right_node = arena.get(*right)?;
            if let AstNode::PropertyAccess { property, .. } = left_node {
                self.emit_ident(property);
                self.buffer.push_str(": ");
                self.emit_expression(arena, *right, false)?;
                return Ok(());
            } else if let AstNode::PropertyAccess { property, .. } = right_node {
                self.emit_ident(property);
                self.buffer.push_str(": ");
                self.emit_expression(arena, *left, false)?;
                return Ok(());
            } else if let AstNode::Identifier(ident) = left_node {
                self.emit_ident(ident);
                self.buffer.push_str(": ");
                self.emit_expression(arena, *right, false)?;
                return Ok(());
            } else if let AstNode::Identifier(ident) = right_node {
                self.emit_ident(ident);
                self.buffer.push_str(": ");
                self.emit_expression(arena, *left, false)?;
                return Ok(());
            }
        }
        self.emit_expression(arena, pred_handle, false)
    }

    fn emit_node_pattern(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::NodePattern {
            variable,
            label_expression,
            predicates,
        } = node
        {
            self.buffer.push('(');
            let variable = variable
                .clone()
                .or_else(|| self.age_pattern_variables.get(&handle).cloned());
            if let Some(var) = variable.as_deref() {
                self.emit_ident(var);
            }
            if self.falkordb
                && let Some(expr) = label_expression
                && expr.to_conjunction_labels().is_none()
            {
                return Err(Error::UnsupportedFeature {
                    dialect: "falkordb".to_string(),
                    feature: "Label expressions with disjunction ('|'), negation ('!'), grouping, or wildcard ('%') - FalkorDB only supports colon-separated label conjunctions such as '(:Person:Admin)'"
                        .to_string(),
                });
            }
            crate::emitters::emit_cypher_node_labels(&mut self.buffer, label_expression.as_ref());
            let mut emitted_inline = 0usize;
            for &pred_handle in predicates {
                if self.age_where_pushed_predicates
                    && self
                        .age_moved_pattern_predicates
                        .contains(&(handle, pred_handle))
                {
                    continue;
                }
                if emitted_inline == 0 {
                    self.buffer.push_str(" {");
                } else {
                    self.buffer.push_str(", ");
                }
                self.emit_pattern_predicate(arena, pred_handle)?;
                emitted_inline += 1;
            }
            if emitted_inline > 0 {
                self.buffer.push('}');
            }
            self.buffer.push(')');
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected NodePattern, got {node:?}"
            )))
        }
    }

    fn emit_edge_pattern(
        &mut self,
        arena: &QueryAstArena,
        handle: NodeHandle,
        quantified_rel: bool,
    ) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::EdgePattern {
            variable,
            label_expression,
            direction,
            min_hops,
            max_hops,
            predicates,
            target_node,
        } = node
        {
            match direction {
                Direction::Incoming => self.buffer.push_str("<-["),
                Direction::Outgoing | Direction::Undirected => self.buffer.push_str("-["),
            }

            let variable = variable
                .clone()
                .or_else(|| self.age_pattern_variables.get(&handle).cloned());
            if let Some(var) = variable.as_deref() {
                self.emit_ident(var);
            }

            if self.falkordb
                && let Some(expr) = label_expression
                && expr.to_disjunction_labels().is_none()
            {
                return Err(Error::UnsupportedFeature {
                    dialect: "falkordb".to_string(),
                    feature: "Relationship type expressions with conjunction ('&'), negation ('!'), grouping, or wildcard ('%') - FalkorDB only supports a single type or an alternation such as '-[:KNOWS|LIKES]->'"
                        .to_string(),
                });
            }
            crate::emitters::emit_cypher_edge_labels(&mut self.buffer, label_expression.as_ref());

            let has_quantifier = min_hops.is_some() || max_hops.is_some();
            if has_quantifier && !quantified_rel {
                self.buffer.push('*');
                if let Some(min) = min_hops {
                    self.buffer.push_str(&min.to_string());
                } else if max_hops.is_some() {
                    self.buffer.push('1');
                }
                self.buffer.push_str("..");
                if let Some(max) = max_hops {
                    self.buffer.push_str(&max.to_string());
                }
            }

            let mut emitted_inline = 0usize;
            for &pred_handle in predicates {
                if self.age_where_pushed_predicates
                    && self
                        .age_moved_pattern_predicates
                        .contains(&(handle, pred_handle))
                {
                    continue;
                }
                if emitted_inline == 0 {
                    self.buffer.push_str(" {");
                } else {
                    self.buffer.push_str(", ");
                }
                self.emit_pattern_predicate(arena, pred_handle)?;
                emitted_inline += 1;
            }
            if emitted_inline > 0 {
                self.buffer.push('}');
            }

            match direction {
                Direction::Outgoing => self.buffer.push_str("]->"),
                Direction::Incoming | Direction::Undirected => self.buffer.push_str("]-"),
            }

            if has_quantifier && quantified_rel {
                let min = min_hops.unwrap_or(1);
                self.buffer.push('{');
                self.buffer.push_str(&min.to_string());
                self.buffer.push(',');
                if let Some(max) = max_hops {
                    self.buffer.push_str(&max.to_string());
                }
                self.buffer.push('}');
            }

            self.emit_node_pattern(arena, *target_node)?;
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected EdgePattern, got {node:?}"
            )))
        }
    }

    fn path_has_unbounded_quantifier(arena: &QueryAstArena, handle: NodeHandle) -> Result<bool> {
        match arena.get(handle)? {
            AstNode::PathChain { edges, .. } => {
                for &edge_handle in edges {
                    if let AstNode::EdgePattern {
                        min_hops, max_hops, ..
                    } = arena.get(edge_handle)?
                        && min_hops.is_some()
                        && max_hops.is_none()
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            _ => Ok(false),
        }
    }

    fn match_mode_prefix_cypher_25(
        &self,
        arena: &QueryAstArena,
        paths: &[NodeHandle],
    ) -> Result<Option<&'static str>> {
        if !self.cypher_25 {
            return Ok(None);
        }
        let mut saw_trail = false;
        let mut saw_walk = false;
        let mut has_unbounded = false;
        for &path_handle in paths {
            if let AstNode::PathChain { path_mode, .. } = arena.get(path_handle)? {
                match path_mode {
                    PathMode::Trail => saw_trail = true,
                    PathMode::Walk => {
                        saw_walk = true;
                        if Self::path_has_unbounded_quantifier(arena, path_handle)? {
                            has_unbounded = true;
                        }
                    }
                    PathMode::None | PathMode::Simple | PathMode::Acyclic => {}
                }
            }
        }
        if saw_walk && !has_unbounded {
            Ok(Some("REPEATABLE ELEMENTS "))
        } else if saw_trail {
            Ok(Some("DIFFERENT RELATIONSHIPS "))
        } else {
            Ok(None)
        }
    }

    fn emit_path(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        self.emit_path_inner(arena, handle, true)
    }

    fn emit_path_inner(
        &mut self,
        arena: &QueryAstArena,
        handle: NodeHandle,
        allow_path_mode: bool,
    ) -> Result<()> {
        let node = arena.get(handle)?;
        match node {
            AstNode::NodePattern { .. } => self.emit_node_pattern(arena, handle),
            AstNode::PathChain {
                path_variable,
                path_mode,
                start_node,
                edges,
            } => {
                let emit_acyclic =
                    allow_path_mode && self.cypher_25 && *path_mode == PathMode::Acyclic;
                let emits_match_mode = allow_path_mode
                    && self.cypher_25
                    && (*path_mode == PathMode::Trail
                        || (*path_mode == PathMode::Walk
                            && !Self::path_has_unbounded_quantifier(arena, handle)?));
                if *path_mode != PathMode::None && !emit_acyclic && !emits_match_mode {
                    tracing::warn!(
                        mode = path_mode.as_str(),
                        "Cypher does not support explicit path search modes ({}); omitting mode keyword to maintain syntax compatibility",
                        path_mode.as_str()
                    );
                }
                if let Some(var) = path_variable {
                    self.emit_ident(var);
                    self.buffer.push_str(" = ");
                }
                if emit_acyclic {
                    self.buffer.push_str("ACYCLIC ");
                }
                self.emit_node_pattern(arena, *start_node)?;
                for &edge_handle in edges {
                    self.emit_edge_pattern(arena, edge_handle, emit_acyclic)?;
                }
                Ok(())
            }
            AstNode::MatchClause { paths, .. } if !paths.is_empty() => {
                for (p_idx, &p) in paths.iter().enumerate() {
                    if p_idx > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_path_inner(arena, p, allow_path_mode)?;
                }
                Ok(())
            }
            AstNode::QueryStatement { .. } => {
                let mut matches = arena.get(handle)?.query_matches().enumerate().peekable();
                if matches.peek().is_none() {
                    return Err(Error::AstInvariantViolation(format!(
                        "Expected PathChain or NodePattern, got {node:?}"
                    )));
                }
                for (m_idx, m) in matches {
                    if m_idx > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_path_inner(arena, m, allow_path_mode)?;
                }
                Ok(())
            }
            other => Err(Error::AstInvariantViolation(format!(
                "Expected PathChain or NodePattern, got {other:?}"
            ))),
        }
    }

    /// Emits a literal using the emitter's standard parameter convention.
    ///
    /// `node_handle` is present for literal AST nodes so repeated use of the
    /// same node reuses its parameter; folded constants have no AST node.
    fn emit_literal_value(
        &mut self,
        lit: &LiteralValue,
        node_handle: Option<NodeHandle>,
    ) -> Result<()> {
        if self.emit_typed_literal(lit)? {
            self.saw_literal = true;
            return Ok(());
        }
        if self.inline_literal_names {
            self.saw_literal = true;
            self.buffer.push_str(&lit.to_string());
            return Ok(());
        }
        self.saw_literal = true;
        if let LiteralValue::Float64(value) = lit
            && !value.is_finite()
        {
            self.emit_non_finite_float(*value);
            return Ok(());
        }
        if literal_contains_non_finite(lit) {
            self.emit_inline_literal(lit)?;
            return Ok(());
        }
        if let Some(handle) = node_handle
            && let Some(param_name) = self.node_params.get(&handle)
        {
            self.buffer.push('$');
            self.buffer.push_str(param_name);
            return Ok(());
        }
        let param_name = crate::emitters::generated_param_name(self.param_counter);
        self.param_counter += 1;
        self.buffer.push('$');
        self.buffer.push_str(&param_name);
        self.parameters.insert(param_name.clone(), lit.clone());
        if let Some(handle) = node_handle {
            self.node_params.insert(handle, param_name);
        }
        Ok(())
    }

    /// Emits a folded Apache AGE constant, reusing the parameter bound for an
    /// earlier folded constant of the same value in this statement.
    fn emit_age_folded_literal(&mut self, lit: &LiteralValue) -> Result<()> {
        if self.inline_literal_names {
            return self.emit_literal_value(lit, None);
        }
        if let Some((_, param_name)) = self
            .age_folded_parameters
            .iter()
            .find(|(value, _)| value == lit)
        {
            self.saw_literal = true;
            self.buffer.push('$');
            self.buffer.push_str(param_name);
            return Ok(());
        }
        self.emit_literal_value(lit, None)?;
        let param_name = crate::emitters::generated_param_name(self.param_counter - 1);
        self.age_folded_parameters.push((lit.clone(), param_name));
        Ok(())
    }

    fn emit_expression(
        &mut self,
        arena: &QueryAstArena,
        handle: NodeHandle,
        nested: bool,
    ) -> Result<()> {
        let node = arena.get(handle)?;
        match node {
            AstNode::Identifier(id) => {
                if self.is_bound_dotted_alias(id) {
                    self.emit_alias(id);
                } else {
                    self.emit_ident(id);
                }
                Ok(())
            }
            AstNode::NodePattern {
                variable: Some(var),
                ..
            } => {
                self.emit_ident(var);
                Ok(())
            }
            AstNode::EdgePattern {
                variable: Some(var),
                ..
            } => {
                self.emit_ident(var);
                Ok(())
            }
            AstNode::Parameter(param) => {
                self.buffer.push('$');
                self.buffer.push_str(param);
                Ok(())
            }
            AstNode::PropertyAccess { target, property } => {
                self.emit_expression(arena, *target, false)?;
                if !property.is_empty() {
                    self.buffer.push('.');
                    self.emit_ident(property);
                }
                Ok(())
            }
            AstNode::LabelPredicate { variable, labels } => {
                if self.cypher_25 {
                    self.emit_ident(variable);
                    self.buffer.push_str(" IS LABELED ");
                    for (index, label) in labels.iter().enumerate() {
                        if index > 0 {
                            self.buffer.push('&');
                        }
                        self.buffer.push_str(label);
                    }
                    return Ok(());
                }
                if self.age_label_predicates {
                    let wrap = nested && labels.len() > 1;
                    if wrap {
                        self.buffer.push('(');
                    }
                    for (index, label) in labels.iter().enumerate() {
                        if index > 0 {
                            self.buffer.push_str(" AND ");
                        }
                        self.buffer.push_str("label(");
                        self.emit_ident(variable);
                        self.buffer.push_str(") = '");
                        self.buffer.push_str(label);
                        self.buffer.push('\'');
                    }
                    if wrap {
                        self.buffer.push(')');
                    }
                    return Ok(());
                }
                self.emit_ident(variable);
                for label in labels {
                    self.buffer.push(':');
                    self.buffer.push_str(label);
                }
                Ok(())
            }
            AstNode::Literal(lit) => self.emit_literal_value(lit, Some(handle)),
            AstNode::BinaryExpression { left, op, right } => {
                if self.dialect_name == "age"
                    && matches!(
                        op,
                        BinaryOp::Lt | BinaryOp::Lte | BinaryOp::Gt | BinaryOp::Gte
                    )
                    && let (
                        AstNode::Literal(LiteralValue::String(left_text)),
                        AstNode::Literal(LiteralValue::String(right_text)),
                    ) = (arena.get(*left)?, arena.get(*right)?)
                {
                    let ordering = left_text.cmp(right_text);
                    let result = match op {
                        BinaryOp::Lt => ordering.is_lt(),
                        BinaryOp::Lte => ordering.is_le(),
                        BinaryOp::Gt => ordering.is_gt(),
                        BinaryOp::Gte => ordering.is_ge(),
                        _ => false,
                    };
                    self.buffer.push_str(if result { "true" } else { "false" });
                    return Ok(());
                }
                if matches!(op, BinaryOp::NotIn) {
                    if nested {
                        self.buffer.push('(');
                    }
                    self.buffer.push_str("NOT (");
                    self.emit_expression(arena, *left, true)?;
                    self.buffer.push_str(" IN ");
                    if !(self.dialect_name == "age" && self.emit_age_in_operand(arena, *right)?) {
                        self.emit_expression(arena, *right, true)?;
                    }
                    self.buffer.push(')');
                    if nested {
                        self.buffer.push(')');
                    }
                    return Ok(());
                }
                if nested {
                    self.buffer.push('(');
                }
                self.emit_expression(arena, *left, true)?;
                match op {
                    BinaryOp::Concat => self.buffer.push_str(" + "),
                    other => {
                        self.buffer.push(' ');
                        self.buffer.push_str(&other.to_string());
                        self.buffer.push(' ');
                    }
                }
                if *op == BinaryOp::In
                    && self.dialect_name == "age"
                    && self.emit_age_in_operand(arena, *right)?
                {
                } else {
                    self.emit_expression(arena, *right, true)?;
                }
                if nested {
                    self.buffer.push(')');
                }
                Ok(())
            }
            AstNode::UnaryExpression { op, operand } => match op {
                UnaryOp::Not => {
                    self.buffer.push_str("NOT (");
                    self.emit_expression(arena, *operand, false)?;
                    self.buffer.push(')');
                    Ok(())
                }
                UnaryOp::Neg => {
                    self.buffer.push('-');
                    self.emit_expression(arena, *operand, true)
                }
                UnaryOp::IsNull => {
                    self.emit_expression(arena, *operand, true)?;
                    self.buffer.push_str(" IS NULL");
                    Ok(())
                }
                UnaryOp::IsNotNull => {
                    self.emit_expression(arena, *operand, true)?;
                    self.buffer.push_str(" IS NOT NULL");
                    Ok(())
                }
            },
            AstNode::FunctionCall { name, arguments } => {
                if let Some(kind) = arena.selectin_metadata_kind(handle)
                    && arguments.len() == 1
                {
                    let fn_name = match kind {
                        crate::ast::SelectInMetadataKind::ElementId => {
                            if self.falkordb || self.dialect_name == "age" {
                                "id"
                            } else {
                                "elementId"
                            }
                        }
                        crate::ast::SelectInMetadataKind::Labels => "labels",
                    };
                    self.buffer.push_str(fn_name);
                    self.buffer.push('(');
                    self.emit_expression(arena, arguments[0], false)?;
                    self.buffer.push(')');
                    return Ok(());
                }
                // Cypher has no `power()` function; exponentiation is the infix `^`
                // operator, which openCypher engines (Neo4j, Memgraph, FalkorDB) and
                // Apache AGE all implement.
                if name.eq_ignore_ascii_case("power") && arguments.len() == 2 {
                    self.buffer.push('(');
                    self.emit_expression(arena, arguments[0], true)?;
                    self.buffer.push_str(" ^ ");
                    self.emit_expression(arena, arguments[1], true)?;
                    self.buffer.push(')');
                    return Ok(());
                }
                if self.dialect_name == "age"
                    && let Some(folded) = age_fold_constant_function_call(arena, name, arguments)?
                {
                    self.emit_age_folded_literal(&folded)?;
                    return Ok(());
                }
                if self.falkordb && name.eq_ignore_ascii_case("round") && arguments.len() > 1 {
                    return Err(Error::UnsupportedFeature {
                        dialect: "falkordb".to_string(),
                        feature: "multi-argument round(expr, precision) (FalkorDB's round() only accepts one argument)".to_string(),
                    });
                }
                let cypher_func = resolve_cypher_function_name(
                    name,
                    arguments.len(),
                    self.cypher_25,
                    self.dialect_name,
                )?;
                self.buffer.push_str(cypher_func);
                self.buffer.push('(');
                for (i, &arg) in arguments.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_expression(arena, arg, false)?;
                }
                self.buffer.push(')');
                Ok(())
            }
            AstNode::CaseExpression {
                operand,
                when_then_branches,
                else_branch,
            } => {
                self.buffer.push_str("CASE");
                if let Some(op) = operand {
                    self.buffer.push(' ');
                    self.emit_expression(arena, *op, false)?;
                }
                for (when_expr, then_expr) in when_then_branches {
                    self.buffer.push_str(" WHEN ");
                    self.emit_expression(arena, *when_expr, false)?;
                    self.buffer.push_str(" THEN ");
                    self.emit_expression(arena, *then_expr, false)?;
                }
                if let Some(else_expr) = else_branch {
                    self.buffer.push_str(" ELSE ");
                    self.emit_expression(arena, *else_expr, false)?;
                }
                self.buffer.push_str(" END");
                Ok(())
            }
            AstNode::ListComprehension {
                variable,
                list_expression,
                where_filter,
                map_expression,
            } => {
                self.buffer.push('[');
                self.emit_ident(variable);
                self.buffer.push_str(" IN ");
                self.emit_expression(arena, *list_expression, false)?;
                if let Some(wh) = where_filter {
                    self.buffer.push_str(" WHERE ");
                    self.emit_expression(arena, *wh, false)?;
                }
                if let Some(map) = map_expression {
                    self.buffer.push_str(" | ");
                    self.emit_expression(arena, *map, false)?;
                }
                self.buffer.push(']');
                Ok(())
            }
            AstNode::PatternComprehension {
                path,
                where_filter,
                projection,
            } => {
                self.buffer.push('[');
                self.emit_path_inner(arena, *path, false)?;
                if let Some(wh) = where_filter {
                    self.buffer.push_str(" WHERE ");
                    self.emit_expression(arena, *wh, false)?;
                }
                self.buffer.push_str(" | ");
                self.emit_expression(arena, *projection, false)?;
                self.buffer.push(']');
                Ok(())
            }
            AstNode::ExistsSubquery { subquery } => {
                if self.falkordb {
                    return Err(Error::UnsupportedFeature {
                        dialect: "falkordb".to_string(),
                        feature: "EXISTS { MATCH ... } existential subqueries (FalkorDB only \
                                  supports openCypher 9 pattern predicates such as \
                                  `WHERE (a)-[:REL]->(b)`)"
                            .to_string(),
                    });
                }
                self.buffer.push_str("EXISTS { ");
                self.emit_subquery_body(arena, *subquery)?;
                self.buffer.push_str(" }");
                Ok(())
            }
            AstNode::CountSubquery { subquery } => {
                if self.falkordb {
                    return Err(Error::UnsupportedFeature {
                        dialect: "falkordb".to_string(),
                        feature: "COUNT { MATCH ... } count subqueries (FalkorDB only supports \
                                  openCypher 9 pattern predicates such as \
                                  `WHERE (a)-[:REL]->(b)`)"
                            .to_string(),
                    });
                }
                self.buffer.push_str("COUNT { ");
                self.emit_subquery_body(arena, *subquery)?;
                self.buffer.push_str(" }");
                Ok(())
            }
            AstNode::CollectSubquery { subquery } => {
                if self.falkordb {
                    return Err(Error::UnsupportedFeature {
                        dialect: "falkordb".to_string(),
                        feature: "COLLECT { ... } subquery expressions (FalkorDB does not support \
                                  COLLECT subqueries; collect the rows with COLLECT(...) over a \
                                  pattern comprehension or run the query on Neo4j or Memgraph)"
                            .to_string(),
                    });
                }
                self.buffer.push_str("COLLECT { ");
                self.emit_subquery_body(arena, *subquery)?;
                self.buffer.push_str(" }");
                Ok(())
            }
            AstNode::ListLiteral(items) => {
                self.buffer.push('[');
                for (i, &item) in items.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_expression(arena, item, false)?;
                }
                self.buffer.push(']');
                Ok(())
            }
            AstNode::MapLiteral(entries) => {
                if !self.name_only_render {
                    crate::emitters::reject_implicit_grouping_in_map(
                        arena,
                        handle,
                        self.dialect_name,
                    )?;
                }
                self.buffer.push('{');
                for (i, (key, value)) in entries.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_map_key(key);
                    self.buffer.push_str(": ");
                    self.emit_expression(arena, *value, false)?;
                }
                self.buffer.push('}');
                Ok(())
            }
            AstNode::MapProjection { target, elements } => {
                if !self.name_only_render {
                    crate::emitters::reject_implicit_grouping_in_map(
                        arena,
                        handle,
                        self.dialect_name,
                    )?;
                }
                self.emit_expression(arena, *target, false)?;
                self.buffer.push_str(" {");
                for (i, element) in elements.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    match element {
                        MapProjectionElement::Property(property) => {
                            self.buffer.push('.');
                            self.emit_map_key(property);
                        }
                        MapProjectionElement::Entry { key, expression } => {
                            self.emit_map_key(key);
                            self.buffer.push_str(": ");
                            self.emit_expression(arena, *expression, false)?;
                        }
                        MapProjectionElement::AllProperties => {
                            self.buffer.push_str(".*");
                        }
                    }
                }
                self.buffer.push('}');
                Ok(())
            }
            other => Err(Error::AstInvariantViolation(format!(
                "Unsupported expression node: {other:?}"
            ))),
        }
    }

    fn emit_subquery_body(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        match node {
            AstNode::NodePattern { .. } | AstNode::PathChain { .. } => {
                self.emit_match_clause(arena, false, &[handle], None)?;
            }
            AstNode::MatchClause {
                optional,
                paths,
                where_clause,
            } => {
                self.emit_match_clause(arena, *optional, paths, *where_clause)?;
            }
            AstNode::QueryStatement { .. } | AstNode::UnionStatement { .. } => {
                let mut nested_emitter = self.nested_subquery_emitter();
                let compiled = nested_emitter.visit_query(arena, handle)?;
                self.buffer.push_str(&compiled.statement);
                self.param_counter = nested_emitter.param_counter;
                self.age_pattern_variable_counter = nested_emitter.age_pattern_variable_counter;
                self.age_comprehension_variable_counter =
                    nested_emitter.age_comprehension_variable_counter;
                self.parameters.extend(compiled.parameters);
            }
            AstNode::WhereClause { .. } => {
                self.emit_where(arena, handle)?;
            }
            _ => {
                self.emit_expression(arena, handle, false)?;
            }
        }
        Ok(())
    }

    fn emit_where(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::WhereClause { root_predicate } = node {
            self.buffer.push_str(" WHERE ");
            self.emit_expression(arena, *root_predicate, false)?;
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected WhereClause, got {node:?}"
            )))
        }
    }

    /// Returns the property name and value expression when `pred_handle` is a property
    /// equality owned by the pattern variable.
    fn age_pattern_predicate_parts(
        arena: &QueryAstArena,
        pred_handle: NodeHandle,
        pattern_var: Option<&str>,
    ) -> Result<Option<(String, NodeHandle)>> {
        let AstNode::BinaryExpression {
            left,
            op: BinaryOp::Eq,
            right,
        } = arena.get(pred_handle)?
        else {
            return Ok(None);
        };
        if let Some((property, target_var)) = Self::age_pattern_property_side(arena, *left)?
            && Self::age_pattern_target_matches(pattern_var, target_var.as_deref())
        {
            return Ok(Some((property, *right)));
        }
        if let Some((property, target_var)) = Self::age_pattern_property_side(arena, *right)?
            && Self::age_pattern_target_matches(pattern_var, target_var.as_deref())
        {
            return Ok(Some((property, *left)));
        }
        Ok(None)
    }

    fn age_pattern_property_side(
        arena: &QueryAstArena,
        handle: NodeHandle,
    ) -> Result<Option<(String, Option<String>)>> {
        match arena.get(handle)? {
            AstNode::PropertyAccess { target, property } => {
                let target_var = match arena.get(*target)? {
                    AstNode::Identifier(variable) => Some(variable.clone()),
                    AstNode::NodePattern { variable, .. } => variable.clone(),
                    _ => None,
                };
                Ok(Some((property.clone(), target_var)))
            }
            AstNode::Identifier(property) => Ok(Some((property.clone(), None))),
            _ => Ok(None),
        }
    }

    fn age_pattern_target_matches(pattern_var: Option<&str>, target_var: Option<&str>) -> bool {
        match (pattern_var, target_var) {
            (Some(pattern), Some(target)) => pattern == target,
            (Some(_), None) | (None, None) => true,
            (None, Some(_)) => false,
        }
    }

    fn collect_age_moved_predicates_in_path(
        &mut self,
        arena: &QueryAstArena,
        handle: NodeHandle,
        visited_patterns: &mut Vec<NodeHandle>,
        out: &mut Vec<(NodeHandle, NodeHandle)>,
    ) -> Result<()> {
        match arena.get(handle)? {
            AstNode::NodePattern {
                variable,
                predicates,
                ..
            } => {
                if !visited_patterns.contains(&handle) {
                    visited_patterns.push(handle);
                    self.collect_age_moved_predicates_for_pattern(
                        arena,
                        handle,
                        variable.as_deref(),
                        predicates,
                        out,
                    )?;
                }
            }
            AstNode::EdgePattern {
                variable,
                predicates,
                target_node,
                ..
            } => {
                if !visited_patterns.contains(&handle) {
                    visited_patterns.push(handle);
                    self.collect_age_moved_predicates_for_pattern(
                        arena,
                        handle,
                        variable.as_deref(),
                        predicates,
                        out,
                    )?;
                }
                if !target_node.is_null() {
                    self.collect_age_moved_predicates_in_path(
                        arena,
                        *target_node,
                        visited_patterns,
                        out,
                    )?;
                }
            }
            AstNode::PathChain {
                start_node, edges, ..
            } => {
                self.collect_age_moved_predicates_in_path(
                    arena,
                    *start_node,
                    visited_patterns,
                    out,
                )?;
                for &edge_h in edges {
                    self.collect_age_moved_predicates_in_path(
                        arena,
                        edge_h,
                        visited_patterns,
                        out,
                    )?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn collect_age_moved_predicates_for_pattern(
        &mut self,
        arena: &QueryAstArena,
        handle: NodeHandle,
        variable: Option<&str>,
        predicates: &[NodeHandle],
        out: &mut Vec<(NodeHandle, NodeHandle)>,
    ) -> Result<()> {
        let mut moved = Vec::new();
        for &pred_h in predicates {
            if Self::age_pattern_predicate_parts(arena, pred_h, variable)?.is_some() {
                moved.push(pred_h);
            }
        }
        if moved.is_empty() {
            return Ok(());
        }
        if !self.age_pattern_variables.contains_key(&handle) {
            let binding = match variable {
                Some(variable) => variable.to_string(),
                None => self.age_fresh_pattern_variable(arena),
            };
            self.age_pattern_variables.insert(handle, binding);
        }
        for pred_h in moved {
            self.age_moved_pattern_predicates.insert((handle, pred_h));
            out.push((handle, pred_h));
        }
        Ok(())
    }

    /// Returns a pattern variable name that no AST identifier or bound name uses.
    fn age_fresh_pattern_variable(&mut self, arena: &QueryAstArena) -> String {
        loop {
            let candidate = format!("__age_p{}", self.age_pattern_variable_counter);
            self.age_pattern_variable_counter += 1;
            if !self.age_pattern_variable_in_use(arena, &candidate) {
                return candidate;
            }
        }
    }

    fn age_pattern_variable_in_use(&self, arena: &QueryAstArena, candidate: &str) -> bool {
        if self.in_scope.iter().any(|name| name == candidate) {
            return true;
        }
        arena.nodes().iter().any(|node| match node {
            AstNode::Identifier(name) => name == candidate,
            AstNode::NodePattern { variable, .. }
            | AstNode::EdgePattern { variable, .. }
            | AstNode::PathChain {
                path_variable: variable,
                ..
            } => variable.as_deref() == Some(candidate),
            AstNode::UnwindClause { alias, .. } | AstNode::LoadCsvClause { alias, .. } => {
                alias == candidate
            }
            AstNode::LetClause { variable, .. }
            | AstNode::ListComprehension { variable, .. }
            | AstNode::LabelPredicate { variable, .. }
            | AstNode::SetLabels { variable, .. } => variable == candidate,
            AstNode::ReturnClause { projections, .. } | AstNode::WithClause { projections, .. } => {
                projections
                    .iter()
                    .any(|projection| projection.alias.as_deref() == Some(candidate))
            }
            AstNode::ProcedureCall { yield_items, .. } => {
                yield_items.iter().any(|item| item == candidate)
            }
            _ => false,
        })
    }

    /// Returns a comprehension variable name that no AST identifier or bound name uses.
    fn age_fresh_comprehension_variable(&mut self, arena: &QueryAstArena) -> String {
        loop {
            let candidate = format!("__age_c{}", self.age_comprehension_variable_counter);
            self.age_comprehension_variable_counter += 1;
            if !self.age_pattern_variable_in_use(arena, &candidate) {
                return candidate;
            }
        }
    }

    /// Returns `true` when `handle` is a variable-length edge pattern.
    fn age_pattern_is_quantified_edge(arena: &QueryAstArena, handle: NodeHandle) -> Result<bool> {
        Ok(matches!(
            arena.get(handle)?,
            AstNode::EdgePattern {
                min_hops,
                max_hops,
                ..
            } if min_hops.is_some() || max_hops.is_some()
        ))
    }

    /// Emits every moved map property of one quantified edge as a single
    /// `size([x IN r WHERE x.k1 = v1 AND ...]) = size(r)` conjunct.
    ///
    /// A quantified edge binds a list of relationships and its inline map filters
    /// every relationship in the path, so the comprehension keeps the exact equality
    /// semantics of a scalar map instead of the agtype containment AGE applies to an
    /// inline map.
    fn emit_age_quantified_edge_predicate(
        &mut self,
        arena: &QueryAstArena,
        pattern: NodeHandle,
        predicates: &[NodeHandle],
        bindings: &HashMap<NodeHandle, String>,
        nested: bool,
    ) -> Result<()> {
        let variable = bindings.get(&pattern).cloned().ok_or_else(|| {
            Error::AstInvariantViolation(format!(
                "Missing AGE pattern variable for moved predicate on {pattern:?}"
            ))
        })?;
        let comprehension = self.age_fresh_comprehension_variable(arena);
        if nested {
            self.buffer.push('(');
        }
        self.buffer.push_str("size([");
        self.emit_ident(&comprehension);
        self.buffer.push_str(" IN ");
        self.emit_ident(&variable);
        self.buffer.push_str(" WHERE ");
        for (index, &pred_handle) in predicates.iter().enumerate() {
            if index > 0 {
                self.buffer.push_str(" AND ");
            }
            let (property, value) =
                Self::age_pattern_predicate_parts(arena, pred_handle, Some(&variable))?
                    .ok_or_else(|| {
                        Error::AstInvariantViolation(format!(
                            "Expected a pattern property equality, got {pred_handle:?}"
                        ))
                    })?;
            self.emit_ident(&comprehension);
            self.buffer.push('.');
            self.emit_ident(&property);
            self.buffer.push_str(" = ");
            // Same rule as a scalar moved equality: keep a non-atom value grouped.
            self.emit_age_predicate_value(arena, value)?;
        }
        self.buffer.push_str("]) = size(");
        self.emit_ident(&variable);
        self.buffer.push(')');
        if nested {
            self.buffer.push(')');
        }
        Ok(())
    }

    fn emit_age_moved_predicate(
        &mut self,
        arena: &QueryAstArena,
        pattern: NodeHandle,
        pred_handle: NodeHandle,
        bindings: &HashMap<NodeHandle, String>,
        nested: bool,
    ) -> Result<()> {
        let variable = bindings.get(&pattern).cloned().ok_or_else(|| {
            Error::AstInvariantViolation(format!(
                "Missing AGE pattern variable for moved predicate on {pattern:?}"
            ))
        })?;
        let (property, value) =
            Self::age_pattern_predicate_parts(arena, pred_handle, Some(&variable))?.ok_or_else(
                || {
                    Error::AstInvariantViolation(format!(
                        "Expected a pattern property equality, got {pred_handle:?}"
                    ))
                },
            )?;
        if nested {
            self.buffer.push('(');
        }
        self.emit_ident(&variable);
        self.buffer.push('.');
        self.emit_ident(&property);
        self.buffer.push_str(" = ");
        // The value must stay parenthesised whenever it is not an atom, or an
        // expression such as `n.a OR n.b` would bind differently as `n.p = n.a OR n.b`.
        self.emit_age_predicate_value(arena, value)?;
        if nested {
            self.buffer.push(')');
        }
        Ok(())
    }

    /// Returns `true` when a moved AGE predicate value needs no parentheses.
    fn age_predicate_value_is_atom(arena: &QueryAstArena, handle: NodeHandle) -> Result<bool> {
        Ok(match arena.get(handle)? {
            AstNode::Literal(_) | AstNode::Parameter(_) | AstNode::Identifier(_) => true,
            AstNode::PropertyAccess { target, .. } => {
                Self::age_predicate_value_is_atom(arena, *target)?
            }
            AstNode::NodePattern {
                variable: Some(_), ..
            }
            | AstNode::EdgePattern {
                variable: Some(_), ..
            } => true,
            _ => false,
        })
    }

    /// Emits one value of a moved AGE pattern property equality.
    ///
    /// A value that is not an atom is wrapped in parentheses so operator precedence
    /// cannot change the equality, and a `PropertyAccess` whose own target is not an
    /// atom groups that target too, so `(a OR b).c` does not become `a OR b.c`.
    fn emit_age_predicate_value(&mut self, arena: &QueryAstArena, value: NodeHandle) -> Result<()> {
        let parenthesise_value = !Self::age_predicate_value_is_atom(arena, value)?;
        if parenthesise_value {
            self.buffer.push('(');
        }
        match arena.get(value)? {
            AstNode::PropertyAccess { target, property }
                if !Self::age_predicate_value_is_atom(arena, *target)? =>
            {
                self.buffer.push('(');
                self.emit_expression(arena, *target, false)?;
                self.buffer.push(')');
                if !property.is_empty() {
                    self.buffer.push('.');
                    self.emit_ident(property);
                }
            }
            _ => self.emit_expression(arena, value, false)?,
        }
        if parenthesise_value {
            self.buffer.push(')');
        }
        Ok(())
    }

    fn emit_match_clause(
        &mut self,
        arena: &QueryAstArena,
        optional: bool,
        paths: &[NodeHandle],
        where_clause: Option<NodeHandle>,
    ) -> Result<bool> {
        if optional {
            self.buffer.push_str("OPTIONAL MATCH ");
        } else {
            self.buffer.push_str("MATCH ");
        }

        if let Some(prefix) = self.match_mode_prefix_cypher_25(arena, paths)? {
            self.buffer.push_str(prefix);
        }

        let previous_variables = std::mem::take(&mut self.age_pattern_variables);
        let previous_moved = std::mem::take(&mut self.age_moved_pattern_predicates);
        let mut moved_preds = Vec::new();
        if self.age_where_pushed_predicates {
            let mut visited_patterns = Vec::new();
            for &path_handle in paths {
                self.collect_age_moved_predicates_in_path(
                    arena,
                    path_handle,
                    &mut visited_patterns,
                    &mut moved_preds,
                )?;
            }
        }
        let bindings = std::mem::take(&mut self.age_pattern_variables);
        let moved_set = std::mem::take(&mut self.age_moved_pattern_predicates);

        self.age_pattern_variables = bindings.clone();
        self.age_moved_pattern_predicates = moved_set;
        for (p_idx, &path_handle) in paths.iter().enumerate() {
            if p_idx > 0 {
                self.buffer.push_str(", ");
            }
            self.emit_path(arena, path_handle)?;
        }
        self.age_pattern_variables = previous_variables;
        self.age_moved_pattern_predicates = previous_moved;

        if moved_preds.is_empty() {
            if let Some(wh) = where_clause {
                self.emit_where(arena, wh)?;
                return Ok(true);
            }
            return Ok(false);
        }

        let existing_where = if let Some(wh) = where_clause {
            let node = arena.get(wh)?;
            if let AstNode::WhereClause { root_predicate } = node {
                Some(*root_predicate)
            } else {
                return Err(Error::AstInvariantViolation(format!(
                    "Expected WhereClause, got {node:?}"
                )));
            }
        } else {
            None
        };
        // A quantified edge binds a list of relationships, so its whole map becomes
        // one size-comprehension conjunct; every other moved predicate stays one
        // equality. Group same-edge entries that the path walk appended consecutively.
        enum AgeMovedGroup {
            Single(NodeHandle, NodeHandle),
            Quantified(NodeHandle, Vec<NodeHandle>),
        }
        let mut groups: Vec<AgeMovedGroup> = Vec::new();
        for &(pattern, pred_handle) in &moved_preds {
            if Self::age_pattern_is_quantified_edge(arena, pattern)? {
                match groups.last_mut() {
                    Some(AgeMovedGroup::Quantified(edge, predicates)) if *edge == pattern => {
                        predicates.push(pred_handle);
                    }
                    _ => groups.push(AgeMovedGroup::Quantified(pattern, vec![pred_handle])),
                }
            } else {
                groups.push(AgeMovedGroup::Single(pattern, pred_handle));
            }
        }
        let total = usize::from(existing_where.is_some()) + groups.len();
        let nested = total > 1;

        self.buffer.push_str(" WHERE ");
        let mut emitted = 0usize;
        if let Some(predicate) = existing_where {
            self.emit_expression(arena, predicate, nested)?;
            emitted += 1;
        }
        for group in groups {
            if emitted > 0 {
                self.buffer.push_str(" AND ");
            }
            match group {
                AgeMovedGroup::Single(pattern, pred_handle) => {
                    self.emit_age_moved_predicate(arena, pattern, pred_handle, &bindings, nested)?;
                }
                AgeMovedGroup::Quantified(pattern, predicates) => {
                    self.emit_age_quantified_edge_predicate(
                        arena,
                        pattern,
                        &predicates,
                        &bindings,
                        nested,
                    )?;
                }
            }
            emitted += 1;
        }
        Ok(true)
    }

    fn emit_projection_item(&mut self, arena: &QueryAstArena, proj: &ProjectionItem) -> Result<()> {
        if proj.is_wildcard {
            self.buffer.push('*');
            return Ok(());
        }
        if let Some(func) = proj.aggregation {
            match func {
                AggregationFunc::Count => self.buffer.push_str("COUNT("),
                AggregationFunc::CountDistinct => self.buffer.push_str("COUNT(DISTINCT "),
                AggregationFunc::Sum => {
                    if self.age_aggregates {
                        self.buffer.push_str("coalesce(sum(");
                    } else {
                        self.buffer.push_str("SUM(");
                    }
                }
                AggregationFunc::Avg => self.buffer.push_str("AVG("),
                AggregationFunc::Min => self.buffer.push_str("MIN("),
                AggregationFunc::Max => self.buffer.push_str("MAX("),
                AggregationFunc::Collect => self.buffer.push_str("COLLECT("),
                AggregationFunc::CollectDistinct => self.buffer.push_str("COLLECT(DISTINCT "),
            }
            self.emit_expression(arena, proj.expression, false)?;
            if self.age_aggregates && func == AggregationFunc::Sum {
                self.buffer.push_str("), 0)");
            } else {
                self.buffer.push(')');
            }
        } else {
            self.emit_expression(arena, proj.expression, false)?;
        }

        if let Some(alias) = &proj.alias {
            self.buffer.push_str(" AS ");
            self.emit_alias(alias);
        }
        Ok(())
    }

    fn emit_return(
        &mut self,
        arena: &QueryAstArena,
        projections: &[ProjectionItem],
        distinct: bool,
        order_by: &[(NodeHandle, bool)],
        skip: Option<PaginationValue>,
        limit: Option<PaginationValue>,
    ) -> Result<()> {
        self.buffer.push_str(" RETURN ");
        if distinct {
            self.buffer.push_str("DISTINCT ");
        }

        for (i, proj) in projections.iter().enumerate() {
            if i > 0 {
                self.buffer.push_str(", ");
            }
            self.emit_projection_item(arena, proj)?;
        }

        let previous_projection_scope = std::mem::replace(
            &mut self.projection_scope,
            projections
                .iter()
                .filter_map(|item| projection_output_name(arena, item))
                .collect(),
        );
        if !order_by.is_empty() {
            self.buffer.push_str(" ORDER BY ");
            for (i, (order_expr, is_asc)) in order_by.iter().enumerate() {
                if i > 0 {
                    self.buffer.push_str(", ");
                }
                self.emit_expression(arena, *order_expr, false)?;
                if *is_asc {
                    self.buffer.push_str(" ASC");
                } else {
                    self.buffer.push_str(" DESC");
                }
            }
        }
        self.projection_scope = previous_projection_scope;

        if let Some(s) = skip {
            self.buffer.push_str(&format!(" SKIP {s}"));
        }

        if let Some(l) = limit {
            self.buffer.push_str(&format!(" LIMIT {l}"));
        }

        Ok(())
    }

    fn emit_set_item(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        match node {
            AstNode::SetItem {
                target,
                value,
                is_merge,
            } => {
                self.emit_expression(arena, *target, false)?;
                if *is_merge {
                    self.buffer.push_str(" += ");
                } else {
                    self.buffer.push_str(" = ");
                }
                if *is_merge && self.dialect_name == "age" {
                    match arena.get(*value)? {
                        AstNode::Literal(lit @ LiteralValue::Map(_)) => {
                            self.emit_inline_literal(lit)?;
                            return Ok(());
                        }
                        AstNode::MapLiteral(_) => {
                            self.emit_expression(arena, *value, false)?;
                            return Ok(());
                        }
                        _ => {
                            return Err(Error::UnsupportedFeature {
                                dialect: "age".to_string(),
                                feature: "SET var += <non-literal map> (Apache AGE requires an inline map literal in `SET var += { ... }` and rejects parameters or non-map expressions)".to_string(),
                            });
                        }
                    }
                }
                self.emit_expression(arena, *value, false)?;
                Ok(())
            }
            AstNode::SetLabels { variable, labels } => {
                self.emit_ident(variable);
                for label in labels {
                    self.buffer.push(':');
                    self.emit_ident(label);
                }
                Ok(())
            }
            other => Err(Error::AstInvariantViolation(format!(
                "Expected SetItem or SetLabels, got {other:?}"
            ))),
        }
    }

    fn emit_create(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::CreateClause { paths } = node {
            self.buffer.push_str("CREATE ");
            for (i, &p) in paths.iter().enumerate() {
                if i > 0 {
                    self.buffer.push_str(", ");
                }
                self.emit_path(arena, p)?;
            }
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected CreateClause, got {node:?}"
            )))
        }
    }

    fn emit_merge(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::MergeClause {
            path,
            on_create_set,
            on_match_set,
        } = node
        {
            self.buffer.push_str("MERGE ");
            self.emit_path(arena, *path)?;

            if !on_create_set.is_empty() {
                self.buffer.push_str(" ON CREATE SET ");
                for (i, &item) in on_create_set.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_set_item(arena, item)?;
                }
            }

            if !on_match_set.is_empty() {
                self.buffer.push_str(" ON MATCH SET ");
                for (i, &item) in on_match_set.iter().enumerate() {
                    if i > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_set_item(arena, item)?;
                }
            }
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected MergeClause, got {node:?}"
            )))
        }
    }

    fn emit_set(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::SetClause { items } = node {
            self.buffer.push_str("SET ");
            for (i, &item) in items.iter().enumerate() {
                if i > 0 {
                    self.buffer.push_str(", ");
                }
                self.emit_set_item(arena, item)?;
            }
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected SetClause, got {node:?}"
            )))
        }
    }

    fn emit_delete(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::DeleteClause { detach, targets } = node {
            if *detach {
                self.buffer.push_str("DETACH DELETE ");
            } else {
                self.buffer.push_str("DELETE ");
            }
            for (i, &t) in targets.iter().enumerate() {
                if i > 0 {
                    self.buffer.push_str(", ");
                }
                self.emit_expression(arena, t, false)?;
            }
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected DeleteClause, got {node:?}"
            )))
        }
    }

    fn emit_remove(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::RemoveClause { items } = node {
            self.buffer.push_str("REMOVE ");
            for (i, &item) in items.iter().enumerate() {
                if i > 0 {
                    self.buffer.push_str(", ");
                }
                self.emit_expression(arena, item, false)?;
            }
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected RemoveClause, got {node:?}"
            )))
        }
    }

    fn emit_unwind(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::UnwindClause { expression, alias } = node {
            self.buffer.push_str("UNWIND ");
            self.emit_expression(arena, *expression, false)?;
            self.buffer.push_str(" AS ");
            self.emit_ident(alias);
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected UnwindClause, got {node:?}"
            )))
        }
    }

    fn emit_load_csv(&mut self, arena: &QueryAstArena, handle: NodeHandle) -> Result<()> {
        let node = arena.get(handle)?;
        if let AstNode::LoadCsvClause {
            url,
            with_headers,
            alias,
        } = node
        {
            self.buffer.push_str("LOAD CSV ");
            if *with_headers {
                self.buffer.push_str("WITH HEADERS ");
            }
            self.buffer.push_str("FROM ");
            self.emit_expression(arena, *url, false)?;
            self.buffer.push_str(" AS ");
            self.emit_ident(alias);
            Ok(())
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected LoadCsvClause, got {node:?}"
            )))
        }
    }

    fn emit_with(
        &mut self,
        arena: &QueryAstArena,
        handle: NodeHandle,
        in_scope_before: &[String],
    ) -> Result<WithEmitOutcome> {
        let node = arena.get(handle)?;
        if let AstNode::WithClause {
            distinct,
            projections,
            order_by,
            skip,
            limit,
            where_clause,
        } = node
        {
            let has_wildcard = projections.iter().any(|item| item.is_wildcard);
            let mut projected_names: Vec<String> = if has_wildcard {
                in_scope_before.to_vec()
            } else {
                Vec::new()
            };
            projected_names.extend(
                projections
                    .iter()
                    .filter_map(|item| projection_output_name(arena, item)),
            );
            let previous_projection_scope =
                std::mem::replace(&mut self.projection_scope, projected_names.clone());
            let all_named = projections
                .iter()
                .all(|item| item.is_wildcard || projection_output_name(arena, item).is_some());
            let order_page = !order_by.is_empty() || skip.is_some() || limit.is_some();

            let where_ids = match where_clause {
                Some(where_clause) => collect_expression_identifiers(arena, *where_clause)?,
                None => Vec::new(),
            };
            let order_ids: Vec<String> = order_by
                .iter()
                .map(|&(expression, _)| collect_expression_identifiers(arena, expression))
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .flatten()
                .collect();
            let projected_set: HashSet<&str> = projected_names.iter().map(String::as_str).collect();
            let before_set: HashSet<&str> = in_scope_before.iter().map(String::as_str).collect();
            let where_references_projected = where_ids
                .iter()
                .any(|name| projected_set.contains(name.as_str()));
            let where_references_unprojected = where_ids.iter().any(|name| {
                before_set.contains(name.as_str()) && !projected_set.contains(name.as_str())
            });
            let only_projected = *distinct
                || projections
                    .iter()
                    .any(|item| projection_is_aggregation(arena, item));
            // A Cypher WITH filters before it sorts and pages, but Memgraph and
            // Apache AGE reject WHERE before ORDER BY/SKIP/LIMIT, and AGE also
            // rejects a WHERE that reads a name the projection drops. Emitting
            // the filter in a first WITH and ordering/paging in a second one
            // keeps the filter-then-order/limit meaning on every engine.
            let split_filter =
                where_clause.is_some() && all_named && (order_page || where_references_unprojected);

            let outcome = if split_filter {
                let case_a = !where_references_projected;
                let mut needed = HashSet::new();
                for name in where_ids.iter().chain(order_ids.iter()) {
                    needed.insert(name.as_str());
                }
                let carried: Vec<String> = in_scope_before
                    .iter()
                    .filter(|name| {
                        needed.contains(name.as_str()) && !projected_set.contains(name.as_str())
                    })
                    .cloned()
                    .collect();
                if !case_a && only_projected && !carried.is_empty() {
                    return Err(Error::InvalidClause(
                        "a WITH with DISTINCT or an aggregation cannot carry the non-projected names its WHERE/ORDER BY reads through a split filter; reference the projected aliases instead".to_string(),
                    ));
                }

                if case_a {
                    self.buffer.push_str("WITH ");
                    if has_wildcard {
                        self.buffer.push('*');
                    } else if in_scope_before.is_empty() {
                        self.buffer.push_str("1 AS __voyager_barrier");
                    } else {
                        self.emit_ident_list(in_scope_before);
                    }
                    if let Some(where_clause) = where_clause {
                        self.emit_where(arena, *where_clause)?;
                    }
                    self.buffer.push_str(" WITH ");
                    if *distinct {
                        self.buffer.push_str("DISTINCT ");
                    }
                    for (index, item) in projections.iter().enumerate() {
                        if index > 0 {
                            self.buffer.push_str(", ");
                        }
                        self.emit_projection_item(arena, item)?;
                    }
                } else {
                    self.buffer.push_str("WITH ");
                    if *distinct {
                        self.buffer.push_str("DISTINCT ");
                    }
                    for (index, item) in projections.iter().enumerate() {
                        if index > 0 {
                            self.buffer.push_str(", ");
                        }
                        self.emit_projection_item(arena, item)?;
                    }
                    for name in &carried {
                        self.buffer.push_str(", ");
                        self.emit_ident(name);
                    }
                    if let Some(where_clause) = where_clause {
                        self.emit_where(arena, *where_clause)?;
                    }
                    self.buffer.push_str(" WITH ");
                    let escaped: Vec<String> = projected_names
                        .iter()
                        .map(|name| self.alias_text(name))
                        .collect();
                    self.buffer.push_str(&escaped.join(", "));
                }

                let order_extras: Vec<String> = in_scope_before
                    .iter()
                    .filter(|name| {
                        order_ids.iter().any(|order| order == *name)
                            && !projected_set.contains(name.as_str())
                    })
                    .cloned()
                    .collect();
                if !order_extras.is_empty() {
                    self.buffer.push_str(", ");
                    self.emit_ident_list(&order_extras);
                }
                let projection_end = self.buffer.len();
                self.emit_order_by(arena, order_by)?;
                self.emit_skip_limit(skip, limit);
                let filter_fallback = if order_extras.is_empty() {
                    if order_page {
                        Some(FilterFallback::NewWith {
                            names: projected_names.clone(),
                        })
                    } else {
                        Some(FilterFallback::Combine {
                            insert_pos: projection_end,
                            where_start: None,
                        })
                    }
                } else {
                    self.buffer.push_str(" WITH ");
                    let escaped: Vec<String> = projected_names
                        .iter()
                        .map(|name| self.alias_text(name))
                        .collect();
                    self.buffer.push_str(&escaped.join(", "));
                    Some(FilterFallback::Combine {
                        insert_pos: self.buffer.len(),
                        where_start: None,
                    })
                };
                WithEmitOutcome {
                    in_scope_after: projected_names.clone(),
                    filter_fallback,
                }
            } else {
                self.buffer.push_str("WITH ");
                if *distinct {
                    self.buffer.push_str("DISTINCT ");
                }
                for (index, item) in projections.iter().enumerate() {
                    if index > 0 {
                        self.buffer.push_str(", ");
                    }
                    self.emit_projection_item(arena, item)?;
                }
                let projection_end = self.buffer.len();
                let mut where_start = None;
                if let Some(where_clause) = where_clause {
                    where_start = Some(self.buffer.len() + " WHERE ".len());
                    self.emit_where(arena, *where_clause)?;
                }
                let where_end = self.buffer.len();
                self.emit_order_by(arena, order_by)?;
                self.emit_skip_limit(skip, limit);
                let filter_fallback = if order_page {
                    Some(FilterFallback::NewWith {
                        names: projected_names.clone(),
                    })
                } else if where_start.is_some() {
                    Some(FilterFallback::Combine {
                        insert_pos: where_end,
                        where_start,
                    })
                } else {
                    Some(FilterFallback::Combine {
                        insert_pos: projection_end,
                        where_start: None,
                    })
                };
                WithEmitOutcome {
                    in_scope_after: projected_names.clone(),
                    filter_fallback,
                }
            };
            self.projection_scope = previous_projection_scope;
            Ok(outcome)
        } else {
            Err(Error::AstInvariantViolation(format!(
                "Expected WithClause, got {node:?}"
            )))
        }
    }

    /// Emits the whole-union `ORDER BY` that follows `NEXT RETURN`.
    ///
    /// Its columns are the output names of the branches, so identifier entries
    /// use the same escaping as the `NEXT RETURN` column list.
    fn emit_union_order_by(
        &mut self,
        arena: &QueryAstArena,
        order_by: &[(NodeHandle, bool)],
    ) -> Result<()> {
        if order_by.is_empty() {
            return Ok(());
        }
        self.buffer.push_str(" ORDER BY ");
        for (index, &(expr_handle, is_asc)) in order_by.iter().enumerate() {
            if index > 0 {
                self.buffer.push_str(", ");
            }
            match arena.get(expr_handle)? {
                AstNode::Identifier(name) => self
                    .buffer
                    .push_str(&crate::emitters::union_output_identifier(name)),
                _ => self.emit_expression(arena, expr_handle, false)?,
            }
            self.buffer.push_str(if is_asc { " ASC" } else { " DESC" });
        }
        Ok(())
    }

    fn emit_order_by(
        &mut self,
        arena: &QueryAstArena,
        order_by: &[(NodeHandle, bool)],
    ) -> Result<()> {
        if order_by.is_empty() {
            return Ok(());
        }
        self.buffer.push_str(" ORDER BY ");
        for (index, &(expr_handle, is_asc)) in order_by.iter().enumerate() {
            if index > 0 {
                self.buffer.push_str(", ");
            }
            self.emit_expression(arena, expr_handle, false)?;
            if is_asc {
                self.buffer.push_str(" ASC");
            } else {
                self.buffer.push_str(" DESC");
            }
        }
        Ok(())
    }

    fn emit_skip_limit(&mut self, skip: &Option<PaginationValue>, limit: &Option<PaginationValue>) {
        if let Some(s) = skip {
            self.buffer.push_str(&format!(" SKIP {s}"));
        }
        if let Some(l) = limit {
            self.buffer.push_str(&format!(" LIMIT {l}"));
        }
    }
}

/// Returns the output column name a union branch exposes for `projection`.
///
/// The name is the explicit alias when present, otherwise the projection text
/// the Cypher emitters write, with literals rendered inline so the comparison
/// does not depend on compiler-generated parameter numbering. `contains_literal`
/// reports that the projection has a literal, whose emitted parameter name
/// differs between branches even when the expressions match.
pub(crate) fn union_output_name(
    arena: &QueryAstArena,
    projection: &ProjectionItem,
) -> Result<(String, bool)> {
    if let Some(alias) = &projection.alias {
        return Ok((alias.clone(), false));
    }
    let mut emitter = CypherEmitter {
        inline_literal_names: true,
        name_only_render: true,
        ..Default::default()
    };
    emitter.emit_projection_item(arena, projection)?;
    Ok((std::mem::take(&mut emitter.buffer), emitter.saw_literal))
}

impl Default for CypherEmitter {
    fn default() -> Self {
        Self::new()
    }
}

impl AstVisitor for CypherEmitter {
    fn visit_query(&mut self, arena: &QueryAstArena, root: NodeHandle) -> Result<CompiledQuery> {
        crate::emitters::validate_query_identifiers(arena, root)?;
        if !self.preserve_state {
            self.buffer.clear();
            self.parameters.clear();
            self.node_params.clear();
            self.param_counter = 0;
            self.age_folded_parameters.clear();
            self.age_inlined_lists.clear();
        }

        let root_node = arena.get(root)?;
        match root_node {
            AstNode::QueryStatement {
                execution_mode,
                clauses,
            } => {
                if !self.ignore_execution_mode {
                    match execution_mode {
                        ExecutionMode::Normal => {}
                        ExecutionMode::Explain => {
                            self.buffer.push_str("EXPLAIN ");
                        }
                        ExecutionMode::Profile | ExecutionMode::ExplainAndProfile => {
                            self.buffer.push_str("PROFILE ");
                        }
                    }
                }

                let mut has_emitted = false;
                let mut can_attach_where = false;
                let mut columns = Vec::new();
                self.in_scope.clear();
                self.mutation_barrier = false;
                self.last_filter_fallback = None;

                for clause in clauses {
                    match *clause {
                        QueryClause::LoadCsv(load_csv_handle) => {
                            self.emit_read_barrier();
                            if has_emitted {
                                self.buffer.push(' ');
                            }
                            has_emitted = true;
                            can_attach_where = false;
                            self.last_filter_fallback = None;
                            self.emit_load_csv(arena, load_csv_handle)?;
                            if let AstNode::LoadCsvClause { alias, .. } =
                                arena.get(load_csv_handle)?
                            {
                                self.bind_names([alias.clone()]);
                            }
                        }
                        QueryClause::Unwind(unwind_handle) => {
                            self.emit_read_barrier();
                            if has_emitted {
                                self.buffer.push(' ');
                            }
                            has_emitted = true;
                            can_attach_where = false;
                            self.last_filter_fallback = None;
                            self.emit_unwind(arena, unwind_handle)?;
                            if let AstNode::UnwindClause { alias, .. } = arena.get(unwind_handle)? {
                                self.bind_names([alias.clone()]);
                            }
                        }
                        QueryClause::Match(match_handle) => {
                            self.emit_read_barrier();
                            if has_emitted {
                                self.buffer.push(' ');
                            }
                            has_emitted = true;
                            self.last_filter_fallback = None;

                            let match_node = arena.get(match_handle)?;
                            if let AstNode::MatchClause {
                                optional,
                                paths,
                                where_clause,
                            } = match_node
                            {
                                let emitted_where =
                                    self.emit_match_clause(arena, *optional, paths, *where_clause)?;
                                can_attach_where = !emitted_where;
                            }
                            self.bind_match_names(arena, match_handle)?;
                        }
                        QueryClause::Linear(lin_handle) => {
                            let lin_node = arena.get(lin_handle)?;
                            match lin_node {
                                AstNode::LetClause {
                                    variable,
                                    expression,
                                } => {
                                    if has_emitted {
                                        self.buffer.push(' ');
                                    }
                                    has_emitted = true;
                                    self.last_filter_fallback = None;
                                    if self.cypher_25 {
                                        self.buffer.push_str("LET ");
                                        self.emit_ident(variable);
                                        self.buffer.push_str(" = ");
                                        self.emit_expression(arena, *expression, false)?;
                                    } else {
                                        self.buffer.push_str("WITH *, ");
                                        self.emit_expression(arena, *expression, false)?;
                                        self.buffer.push_str(" AS ");
                                        self.emit_ident(variable);
                                        can_attach_where = true;
                                        self.mutation_barrier = false;
                                    }
                                    self.bind_names([variable.clone()]);
                                }
                                AstNode::FilterClause { predicate } => {
                                    if self.cypher_25 {
                                        if has_emitted {
                                            self.buffer.push(' ');
                                        }
                                        has_emitted = true;
                                        self.last_filter_fallback = None;
                                        self.buffer.push_str("FILTER ");
                                        self.emit_expression(arena, *predicate, false)?;
                                    } else {
                                        has_emitted = true;
                                        if let Some(fallback) = self.last_filter_fallback.take() {
                                            self.last_filter_fallback = Some(fallback);
                                            self.emit_filter_after(arena, *predicate)?;
                                        } else if can_attach_where {
                                            self.buffer.push_str(" WHERE ");
                                            self.emit_expression(arena, *predicate, false)?;
                                        } else if self.mutation_barrier {
                                            self.emit_read_barrier();
                                            self.buffer.push_str(" WHERE ");
                                            self.emit_expression(arena, *predicate, false)?;
                                        } else {
                                            self.buffer.push_str(" WITH * WHERE ");
                                            self.emit_expression(arena, *predicate, false)?;
                                        }
                                    }
                                    can_attach_where = false;
                                    self.last_filter_fallback = None;
                                }
                                _ => {}
                            }
                        }
                        QueryClause::With(with_handle) => {
                            if has_emitted {
                                self.buffer.push(' ');
                            }
                            has_emitted = true;
                            let in_scope_before = self.in_scope.clone();
                            let outcome = self.emit_with(arena, with_handle, &in_scope_before)?;
                            self.replace_scope(outcome.in_scope_after);
                            self.last_filter_fallback = outcome.filter_fallback;
                            can_attach_where = false;
                            self.mutation_barrier = false;
                        }
                        QueryClause::Mutation(mut_handle) => {
                            if has_emitted {
                                self.buffer.push(' ');
                            }
                            has_emitted = true;
                            self.last_filter_fallback = None;
                            can_attach_where = false;

                            let mut_node = arena.get(mut_handle)?;
                            match mut_node {
                                AstNode::CreateClause { .. } => {
                                    self.emit_create(arena, mut_handle)?
                                }
                                AstNode::MergeClause { .. } => {
                                    self.emit_merge(arena, mut_handle)?
                                }
                                AstNode::SetClause { .. } => self.emit_set(arena, mut_handle)?,
                                AstNode::DeleteClause { .. } => {
                                    self.emit_delete(arena, mut_handle)?
                                }
                                AstNode::RemoveClause { .. } => {
                                    self.emit_remove(arena, mut_handle)?
                                }
                                other => {
                                    return Err(Error::AstInvariantViolation(format!(
                                        "Unsupported mutation clause in QueryStatement: {other:?}"
                                    )));
                                }
                            }
                            self.bind_mutation_names(arena, mut_handle)?;
                            self.mutation_barrier = true;
                        }
                        QueryClause::ProcedureCall(call_handle) => {
                            self.emit_read_barrier();
                            if has_emitted {
                                self.buffer.push(' ');
                            }
                            has_emitted = true;
                            can_attach_where = false;
                            self.last_filter_fallback = None;
                            self.emit_procedure_call(arena, call_handle)?;
                            if let AstNode::ProcedureCall { yield_items, .. } =
                                arena.get(call_handle)?
                            {
                                self.bind_names(crate::emitters::yield_item_output_names(
                                    yield_items,
                                ));
                            }
                        }
                        QueryClause::CallSubquery(call_handle) => {
                            self.emit_read_barrier();
                            if has_emitted {
                                self.buffer.push(' ');
                            }
                            has_emitted = true;
                            can_attach_where = false;
                            self.last_filter_fallback = None;
                            self.emit_call_subquery(arena, call_handle)?;
                            if let AstNode::CallSubquery { subquery, .. } =
                                arena.get(call_handle)?
                            {
                                self.bind_call_subquery_outputs(arena, *subquery)?;
                            }
                        }
                        QueryClause::Return(ret_handle) => {
                            self.last_filter_fallback = None;
                            let ret_node = arena.get(ret_handle)?;
                            if let AstNode::ReturnClause {
                                distinct,
                                projections,
                                order_by,
                                skip,
                                limit,
                            } = ret_node
                            {
                                self.emit_return(
                                    arena,
                                    projections,
                                    *distinct,
                                    order_by,
                                    skip.clone(),
                                    limit.clone(),
                                )?;
                                columns = crate::emitters::projection_columns(
                                    arena,
                                    projections,
                                    &self.in_scope,
                                );
                            }
                        }
                    }
                }

                if columns.is_empty()
                    && let Some(QueryClause::ProcedureCall(call_handle)) = clauses.last()
                    && let AstNode::ProcedureCall { yield_items, .. } = arena.get(*call_handle)?
                {
                    columns = crate::emitters::yield_item_output_names(yield_items)
                        .into_iter()
                        .map(ColumnMeta::new)
                        .collect();
                }

                let final_mode = if self.ignore_execution_mode {
                    ExecutionMode::Normal
                } else {
                    *execution_mode
                };

                Ok(CompiledQuery::with_columns(
                    std::mem::take(&mut self.buffer),
                    std::mem::take(&mut self.parameters),
                    final_mode,
                    columns,
                ))
            }
            AstNode::UnionStatement {
                execution_mode,
                queries,
                all,
                order_by,
                skip,
                limit,
            } => {
                if queries.len() < 2 {
                    return Err(Error::InvalidClause(
                        "UNION requires at least 2 branches".to_string(),
                    ));
                }
                let final_mode = if self.ignore_execution_mode {
                    ExecutionMode::Normal
                } else {
                    *execution_mode
                };
                if !self.ignore_execution_mode {
                    match execution_mode {
                        ExecutionMode::Normal => {}
                        ExecutionMode::Explain => {
                            self.buffer.push_str("EXPLAIN ");
                        }
                        ExecutionMode::Profile | ExecutionMode::ExplainAndProfile => {
                            self.buffer.push_str("PROFILE ");
                        }
                    }
                }

                for &branch in queries {
                    if let AstNode::UnionStatement {
                        all: nested_all,
                        order_by: nested_order_by,
                        skip: nested_skip,
                        limit: nested_limit,
                        ..
                    } = arena.get(branch)?
                    {
                        if nested_all != all {
                            return Err(Error::InvalidClause(
                                "UNION and UNION ALL cannot be mixed in one UNION chain; use the same operator for every branch".to_string(),
                            ));
                        }
                        if !nested_order_by.is_empty()
                            || nested_skip.is_some()
                            || nested_limit.is_some()
                        {
                            return Err(Error::UnsupportedFeature {
                                dialect: self.dialect_name.to_string(),
                                feature: "a nested UNION with its own ORDER BY/SKIP/LIMIT; apply the ordering and pagination to the outer UNION instead".to_string(),
                            });
                        }
                    }
                }

                let mut columns = Vec::new();
                let mut branch_statements = Vec::with_capacity(queries.len());
                let saved_ignore_execution_mode = self.ignore_execution_mode;
                let saved_preserve_state = self.preserve_state;
                self.ignore_execution_mode = true;
                self.preserve_state = true;
                let mut emitted = Ok(());
                for (index, &branch) in queries.iter().enumerate() {
                    match self.visit_query(arena, branch) {
                        Ok(compiled) => {
                            if index == 0 {
                                columns = compiled.columns;
                            }
                            branch_statements.push(compiled.statement);
                            self.parameters.extend(compiled.parameters);
                        }
                        Err(error) => {
                            emitted = Err(error);
                            break;
                        }
                    }
                }
                self.preserve_state = saved_preserve_state;
                self.ignore_execution_mode = saved_ignore_execution_mode;
                emitted?;

                self.buffer = branch_statements.join(if *all { " UNION ALL " } else { " UNION " });

                if !self.suppress_union_pagination
                    && (!order_by.is_empty() || skip.is_some() || limit.is_some())
                {
                    if !self.cypher_25 {
                        return Err(Error::UnsupportedFeature {
                            dialect: self.dialect_name.to_string(),
                            feature: "a whole-UNION ORDER BY/SKIP/LIMIT; openCypher cannot order the combined UNION result without a CALL subquery. Compile with dialect 'cypher_25' (Neo4j 2026.04+) or order and page each branch instead".to_string(),
                        });
                    }
                    crate::emitters::validate_union_next_return_aliases(
                        arena,
                        queries,
                        "cypher_25",
                    )?;
                    self.buffer.push_str(" NEXT RETURN ");
                    for (index, column) in columns.iter().enumerate() {
                        if index > 0 {
                            self.buffer.push_str(", ");
                        }
                        self.buffer
                            .push_str(&crate::emitters::union_output_identifier(&column.name));
                    }
                    self.emit_union_order_by(arena, order_by)?;
                    self.emit_skip_limit(skip, limit);
                }

                Ok(CompiledQuery::with_columns(
                    std::mem::take(&mut self.buffer),
                    std::mem::take(&mut self.parameters),
                    final_mode,
                    columns,
                ))
            }
            AstNode::ProcedureCall {
                execution_mode,
                yield_items,
                ..
            } => {
                if !self.ignore_execution_mode {
                    match execution_mode {
                        ExecutionMode::Normal => {}
                        ExecutionMode::Explain => {
                            self.buffer.push_str("EXPLAIN ");
                        }
                        ExecutionMode::Profile | ExecutionMode::ExplainAndProfile => {
                            self.buffer.push_str("PROFILE ");
                        }
                    }
                }

                self.emit_procedure_call(arena, root)?;

                let final_mode = if self.ignore_execution_mode {
                    ExecutionMode::Normal
                } else {
                    *execution_mode
                };

                let columns: Vec<ColumnMeta> = yield_items
                    .iter()
                    .map(|item| ColumnMeta::new(item.clone()))
                    .collect();

                Ok(CompiledQuery::with_columns(
                    std::mem::take(&mut self.buffer),
                    std::mem::take(&mut self.parameters),
                    final_mode,
                    columns,
                ))
            }
            other => Err(Error::AstInvariantViolation(format!(
                "Invalid root AST node: {other:?}"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::ProjectionItem;
    use crate::builder::QueryBuilder;

    #[test]
    fn name_only_render_is_propagated_into_nested_subqueries() {
        let mut builder = QueryBuilder::new();
        builder.r#match().node(Some("p"), vec!["Person"]);
        let subquery = builder.subquery(|sub| {
            sub.r#match().node(Some("q"), vec!["Person"]);
            let name = sub.prop("q", "name");
            let age = sub.prop("q", "age");
            let total = sub.function("sum", vec![age]);
            let map = sub.map_literal(vec![
                ("name".to_string(), name),
                ("total".to_string(), total),
            ]);
            sub.r#return().custom_expr(map, None::<String>);
        });
        let exists = builder.exists_subquery(subquery);
        let projection = ProjectionItem::simple(exists);
        builder.r#return().custom_expr(exists, Some("e"));
        let (arena, root) = builder.build();

        let error = CypherEmitter::new()
            .visit_query(&arena, root)
            .expect_err("the real emission still applies the grouping guard");
        assert!(
            error.to_string().contains("implicit grouping key"),
            "{error}"
        );

        let (name, _) = union_output_name(&arena, &projection)
            .expect("a name-only render applies no dialect guard, including nested subqueries");
        assert!(name.starts_with("EXISTS {"), "{name}");
    }
}
