#![cfg(feature = "serde")]
//! Golden checks for Apache AGE inline pattern property maps.
//!
//! AGE evaluates `{prop: value}` inside a `MATCH` pattern as agtype containment
//! (`@>`), which differs from `=` for list and map values. The AGE emitter therefore
//! re-emits every inline node or edge map on `MATCH`/`OPTIONAL MATCH` as a `WHERE`
//! equality on that clause, parenthesising a non-atom value. A quantified
//! (variable-length) edge filters every relationship in the path, so its map becomes
//! one `size([x IN r WHERE ...]) = size(r)` conjunct instead. `CREATE` and `MERGE`
//! keep inline maps, and the other six dialects are unchanged.

use serde_json::json;
use voyager_ogm::ast::{
    AstNode, BinaryOp, ExecutionMode, LabelExpression, LiteralValue, ProjectionItem, QueryAstArena,
    QueryClause,
};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile};
use voyager_ogm::emitters::AgeEmitter;
use voyager_ogm::spec::{SpecCompileOptions, compile as compile_spec};
use voyager_ogm::visitor::AstVisitor;

const GRAPH: &str = "zz_fixopt21_inline_props";

fn age() -> Dialect {
    Dialect::age(GRAPH)
}

fn age_statement(build: impl FnOnce(&mut QueryBuilder)) -> String {
    let mut builder = QueryBuilder::new();
    build(&mut builder);
    compile(builder, age(), &CompileOptions::default())
        .expect("query should compile for AGE")
        .statement
}

#[test]
fn age_moves_builder_node_map_to_where() {
    let statement = age_statement(|builder| {
        builder
            .r#match()
            .node_with_props(
                Some("p"),
                vec!["Person"],
                vec![("name", LiteralValue::String("Alice".to_string()))],
            )
            .field("p", "name", Some("name"));
    });

    assert!(
        statement.contains("MATCH (p:Person) WHERE p.name = $__v0"),
        "AGE must move the inline node map to a WHERE equality: {statement}"
    );
    assert!(
        !statement.contains("{name:"),
        "AGE must not emit an inline node map: {statement}"
    );
}

#[test]
fn age_moves_builder_list_valued_edge_map_to_where() {
    let statement = age_statement(|builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to_with_props(
                vec!["KNOWS"],
                Some("r"),
                vec![(
                    "tags",
                    LiteralValue::List(vec![LiteralValue::String("a".to_string())]),
                )],
            )
            .node(Some("b"), vec!["Person"])
            .field("a", "name", Some("name"));
    });

    assert!(
        statement.contains("WHERE r.tags = $__v0"),
        "AGE must move the inline edge map to a WHERE equality: {statement}"
    );
    assert!(
        !statement.contains("{tags:"),
        "AGE must not emit an inline edge map: {statement}"
    );
}

#[test]
fn age_moves_quantified_edge_map_to_a_size_predicate() {
    let statement = age_statement(|builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to_with_props(
                vec!["KNOWS"],
                Some("r"),
                vec![(
                    "tags",
                    LiteralValue::List(vec![LiteralValue::String("a".to_string())]),
                )],
            )
            .hops(1, 2)
            .node(Some("b"), vec!["Person"])
            .field("a", "name", Some("name"));
    });

    assert!(
        statement.contains(
            "MATCH (a:Person)-[r:KNOWS*1..2]->(b:Person) \
             WHERE size([__age_c0 IN r WHERE __age_c0.tags = $__v0]) = size(r)"
        ),
        "a quantified edge map must become a size predicate: {statement}"
    );
    assert!(
        !statement.contains("{tags:"),
        "AGE must not leave the quantified edge map inline: {statement}"
    );
}

#[test]
fn age_quantified_edge_size_predicate_keeps_properties_in_one_conjunct() {
    let statement = age_statement(|builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to_with_props(
                vec!["KNOWS"],
                Some("r"),
                vec![
                    (
                        "tags",
                        LiteralValue::List(vec![LiteralValue::String("a".to_string())]),
                    ),
                    ("weight", LiteralValue::Int64(10)),
                ],
            )
            .hops(1, 3)
            .node(Some("b"), vec!["Person"])
            .field("b", "name", Some("name"));
    });

    assert!(
        statement.contains(
            "WHERE size([__age_c0 IN r WHERE __age_c0.tags = $__v0 AND \
             __age_c0.weight = $__v1]) = size(r)"
        ),
        "one quantified edge must produce one size conjunct: {statement}"
    );
    assert!(
        !statement.contains("AND r.weight ="),
        "the properties must stay inside the comprehension: {statement}"
    );
}

#[test]
fn age_quantified_edge_without_variable_gets_a_fresh_pattern_variable() {
    let statement = age_statement(|builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .to_with_props(
                vec!["KNOWS"],
                None::<&str>,
                vec![(
                    "tags",
                    LiteralValue::List(vec![LiteralValue::String("a".to_string())]),
                )],
            )
            .hops(1, 2)
            .node(Some("b"), vec!["Person"])
            .field("a", "name", Some("name"));
    });

    assert!(
        statement.contains(
            "MATCH (a:Person)-[__age_p0:KNOWS*1..2]->(b:Person) \
             WHERE size([__age_c0 IN __age_p0 WHERE __age_c0.tags = $__v0]) = \
             size(__age_p0)"
        ),
        "an anonymous quantified edge needs a fresh pattern and comprehension variable: {statement}"
    );
}

#[test]
fn age_quantified_edge_value_keeps_parentheses() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("a"), vec!["Person"]);
    let left = builder.prop("a", "x");
    let right = builder.prop("a", "y");
    let value = builder.binary_expr(left, BinaryOp::Or, right);
    builder
        .to_with_prop_exprs(vec!["KNOWS"], Some("r"), vec![("p", value)])
        .hops(1, 2)
        .node(Some("b"), vec!["Person"])
        .field("b", "name", Some("name"));
    let statement = compile(builder, age(), &CompileOptions::default())
        .expect("query should compile for AGE")
        .statement;

    assert!(
        statement.contains("__age_c0.p = (a.x OR a.y)"),
        "a non-atom value must stay parenthesised inside the comprehension: {statement}"
    );
}

#[test]
fn age_optional_match_quantified_edge_map_stays_on_the_optional_clause() {
    let statement = age_statement(|builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .optional_match()
            .node(Some("b"), vec!["Person"])
            .to_with_props(
                vec!["KNOWS"],
                Some("r"),
                vec![(
                    "tags",
                    LiteralValue::List(vec![LiteralValue::String("a".to_string())]),
                )],
            )
            .hops(1, 2)
            .node(Some("c"), vec!["Person"])
            .r#match()
            .node(Some("d"), vec!["City"])
            .field("a", "name", Some("name"));
    });

    assert!(
        statement.contains(
            "OPTIONAL MATCH (b:Person)-[r:KNOWS*1..2]->(c:Person) \
             WHERE size([__age_c0 IN r WHERE __age_c0.tags = $__v0]) = size(r) \
             MATCH (d:City)"
        ),
        "the quantified-edge WHERE must attach to the OPTIONAL clause: {statement}"
    );
}

#[test]
fn age_comprehension_variable_avoids_an_existing_name() {
    let statement = age_statement(|builder| {
        builder
            .match_node(Some("__age_c0"), vec!["Person"])
            .to_with_props(
                vec!["KNOWS"],
                Some("r"),
                vec![(
                    "tags",
                    LiteralValue::List(vec![LiteralValue::String("a".to_string())]),
                )],
            )
            .hops(1, 2)
            .node(Some("b"), vec!["Person"])
            .field("__age_c0", "name", Some("name"));
    });

    assert!(
        statement.contains("size([__age_c1 IN r WHERE __age_c1.tags = $__v0]) = size(r)"),
        "the comprehension variable must not collide with a user variable: {statement}"
    );
}

#[test]
fn age_parenthesises_expression_values_in_moved_maps() {
    fn expression_statement(
        build: impl FnOnce(&mut QueryBuilder) -> voyager_ogm::ast::NodeHandle,
    ) -> String {
        let mut builder = QueryBuilder::new();
        let value = build(&mut builder);
        builder
            .r#match()
            .node_with_prop_exprs(Some("n"), vec!["Person"], vec![("p", value)])
            .field("n", "name", Some("name"));
        compile(builder, age(), &CompileOptions::default())
            .expect("query should compile for AGE")
            .statement
    }

    let or_value = expression_statement(|builder| {
        let left = builder.prop("n", "a");
        let right = builder.prop("n", "b");
        builder.binary_expr(left, BinaryOp::Or, right)
    });
    assert!(
        or_value.contains("WHERE n.p = (n.a OR n.b)"),
        "an OR value must stay parenthesised: {or_value}"
    );

    let and_value = expression_statement(|builder| {
        let left = builder.prop("n", "a");
        let right = builder.prop("n", "b");
        builder.binary_expr(left, BinaryOp::And, right)
    });
    assert!(
        and_value.contains("WHERE n.p = (n.a AND n.b)"),
        "an AND value must stay parenthesised: {and_value}"
    );

    let comparison_value = expression_statement(|builder| {
        let left = builder.prop("n", "a");
        let right = builder.prop("n", "b");
        builder.binary_expr(left, BinaryOp::Eq, right)
    });
    assert!(
        comparison_value.contains("WHERE n.p = (n.a = n.b)"),
        "a chained comparison value must stay parenthesised: {comparison_value}"
    );

    let in_value = expression_statement(|builder| {
        let left = builder.prop("n", "a");
        let one = builder.literal(1i64);
        let two = builder.literal(2i64);
        let list = builder.list_literal(vec![one, two]);
        builder.binary_expr(left, BinaryOp::In, list)
    });
    assert!(
        in_value.contains("WHERE n.p = (n.a IN ["),
        "an IN value must stay parenthesised: {in_value}"
    );

    let case_value = expression_statement(|builder| {
        let when = builder.prop("n", "a");
        let then = builder.prop("n", "b");
        let otherwise = builder.prop("n", "c");
        builder.case_when(None, vec![(when, then)], Some(otherwise))
    });
    assert!(
        case_value.contains("WHERE n.p = (CASE WHEN n.a THEN n.b ELSE n.c END)"),
        "a CASE value must stay parenthesised: {case_value}"
    );

    let arithmetic_value = expression_statement(|builder| {
        let left = builder.prop("n", "a");
        let right = builder.prop("n", "b");
        builder.math_expr(left, BinaryOp::Add, right)
    });
    assert!(
        arithmetic_value.contains("WHERE n.p = (n.a + n.b)"),
        "an arithmetic value must stay parenthesised: {arithmetic_value}"
    );
}

#[test]
fn age_parenthesises_property_access_over_expression_value() {
    // A `PropertyAccess` whose target is a `BinaryExpression` is not an atom, so the
    // moved equality must keep the value grouped. Neither the builder nor Query Spec
    // can attach a non-identifier target to a `PropertyAccess`, so this shape is built
    // by hand to keep the recursive atom check covered.
    let mut arena = QueryAstArena::new();
    let node_var = arena.alloc(AstNode::Identifier("n".to_string()));
    let left = arena.alloc(AstNode::PropertyAccess {
        target: node_var,
        property: "a".to_string(),
    });
    let right = arena.alloc(AstNode::PropertyAccess {
        target: node_var,
        property: "b".to_string(),
    });
    let or_expr = arena.alloc(AstNode::BinaryExpression {
        left,
        op: BinaryOp::Or,
        right,
    });
    let value = arena.alloc(AstNode::PropertyAccess {
        target: or_expr,
        property: "c".to_string(),
    });
    let map_property = arena.alloc(AstNode::PropertyAccess {
        target: node_var,
        property: "p".to_string(),
    });
    let predicate = arena.alloc(AstNode::BinaryExpression {
        left: map_property,
        op: BinaryOp::Eq,
        right: value,
    });
    let node = arena.alloc(AstNode::NodePattern {
        variable: Some("n".to_string()),
        label_expression: Some(LabelExpression::Label("Person".to_string())),
        predicates: vec![predicate],
    });
    let match_clause = arena.alloc(AstNode::MatchClause {
        optional: false,
        paths: vec![node],
        where_clause: None,
    });
    let projection = arena.alloc(AstNode::PropertyAccess {
        target: node_var,
        property: "name".to_string(),
    });
    let return_clause = arena.alloc(AstNode::ReturnClause {
        distinct: false,
        projections: vec![ProjectionItem {
            expression: projection,
            alias: Some("name".to_string()),
            aggregation: None,
            is_wildcard: false,
        }],
        order_by: Vec::new(),
        skip: None,
        limit: None,
    });
    let root = arena.alloc(AstNode::QueryStatement {
        execution_mode: ExecutionMode::Normal,
        clauses: vec![
            QueryClause::Match(match_clause),
            QueryClause::Return(return_clause),
        ],
    });

    let statement = AgeEmitter::new(GRAPH)
        .visit_query(&arena, root)
        .expect("hand-built query should compile for AGE")
        .statement;

    assert!(
        statement.contains("WHERE n.p = ((n.a OR n.b).c)"),
        "a property access over an expression must stay parenthesised as a whole: {statement}"
    );
}

#[test]
fn age_parenthesises_expression_values_with_other_conjuncts() {
    let mut builder = QueryBuilder::new();
    let left = builder.prop("n", "a");
    let right = builder.prop("n", "b");
    let value = builder.binary_expr(left, BinaryOp::Or, right);
    let one = builder.literal(LiteralValue::Int64(1));
    builder
        .r#match()
        .node_with_prop_exprs(Some("n"), vec!["Person"], vec![("p", value), ("q", one)])
        .field("n", "name", Some("name"));
    let statement = compile(builder, age(), &CompileOptions::default())
        .expect("query should compile for AGE")
        .statement;

    assert!(
        statement.contains("WHERE (n.p = (n.a OR n.b)) AND (n.q = "),
        "every conjunct must keep the value parenthesised: {statement}"
    );
}

#[test]
fn age_moves_query_spec_node_and_edge_maps_to_where() {
    let spec = json!({
        "spec_version": 1,
        "matches": [{
            "paths": [[
                ["node", "a", ["Person"], {"name": ["lit", "Alice"]}],
                [
                    "edge",
                    "outgoing",
                    ["KNOWS"],
                    "r",
                    null,
                    null,
                    {"tags": ["lit", ["a"]]}
                ],
                ["node", "b", ["Person"], null]
            ]]
        }],
        "projections": [["field", "b", "name", "b_name"]]
    });
    let options = SpecCompileOptions {
        use_cache: false,
        ..SpecCompileOptions::default()
    };
    let compiled = compile_spec(&spec, "age", &options).expect("spec should compile for AGE");

    assert!(
        compiled
            .compiled
            .statement
            .contains("WHERE (a.name = $__v0) AND (r.tags = $__v1)"),
        "AGE must move the Query Spec node and edge maps to WHERE: {}",
        compiled.compiled.statement
    );
    assert!(
        !compiled.compiled.statement.contains("{name:")
            && !compiled.compiled.statement.contains("{tags:"),
        "AGE must not emit Query Spec inline maps: {}",
        compiled.compiled.statement
    );
}

#[test]
fn age_create_and_merge_keep_inline_maps() {
    let create = age_statement(|builder| {
        builder.create().node_with_props(
            Some("p"),
            vec!["Person"],
            vec![("name", LiteralValue::String("Alice".to_string()))],
        );
    });
    assert!(
        create.contains("CREATE (p:Person {name: $__v0})"),
        "CREATE must keep the inline map: {create}"
    );

    let merge = age_statement(|builder| {
        builder.merge().node_with_props(
            Some("p"),
            vec!["Person"],
            vec![("id", LiteralValue::Int64(1))],
        );
    });
    assert!(
        merge.contains("MERGE (p:Person {id: $__v0})"),
        "MERGE must keep the inline map: {merge}"
    );
}

#[test]
fn age_optional_match_where_stays_on_the_optional_clause() {
    let statement = age_statement(|builder| {
        builder
            .match_node(Some("a"), vec!["Person"])
            .optional_match()
            .node_with_props(
                Some("b"),
                vec!["Person"],
                vec![("name", LiteralValue::String("Alice".to_string()))],
            )
            .r#match()
            .node(Some("c"), vec!["City"])
            .field("a", "name", Some("name"));
    });

    assert!(
        statement.contains("OPTIONAL MATCH (b:Person) WHERE b.name = $__v0 MATCH (c:City)"),
        "the OPTIONAL MATCH WHERE must attach to the OPTIONAL clause: {statement}"
    );
    assert!(
        !statement.contains("{name:"),
        "AGE must not emit the OPTIONAL MATCH inline map: {statement}"
    );
}

#[test]
fn age_introduces_a_fresh_variable_for_a_map_without_one() {
    let mut builder = QueryBuilder::new();
    builder.r#match().node_with_props(
        None::<&str>,
        vec!["Person"],
        vec![("name", LiteralValue::String("Alice".to_string()))],
    );
    let one = builder.literal(1i64);
    builder.custom_expr(one, Some("one"));
    let statement = compile(builder, age(), &CompileOptions::default())
        .expect("query should compile for AGE")
        .statement;

    assert!(
        statement.contains("(__age_p0:Person) WHERE __age_p0.name = $__v0"),
        "an anonymous inline map needs a fresh pattern variable: {statement}"
    );
    assert!(
        statement.contains("RETURN $__v1 AS one"),
        "the fixture must project the generated parameter: {statement}"
    );
}

#[test]
fn age_fresh_variable_avoids_an_existing_name() {
    let statement = age_statement(|builder| {
        builder
            .match_node(Some("__age_p0"), vec!["Person"])
            .r#match()
            .node_with_props(
                None::<&str>,
                vec!["Person"],
                vec![("name", LiteralValue::String("Alice".to_string()))],
            )
            .field("__age_p0", "name", Some("name"));
    });

    assert!(
        statement.contains("(__age_p1:Person) WHERE __age_p1.name = $__v0"),
        "the generated variable must not collide with a user variable: {statement}"
    );
}

#[test]
fn age_fresh_variable_avoids_an_unwind_alias() {
    let mut builder = QueryBuilder::new();
    let one = builder.literal(1i64);
    builder.unwind(one, "__age_p0");
    builder.r#match().node_with_props(
        None::<&str>,
        vec!["Person"],
        vec![("name", LiteralValue::String("Alice".to_string()))],
    );
    let one = builder.literal(1i64);
    builder.custom_expr(one, Some("one"));
    let statement = compile(builder, age(), &CompileOptions::default())
        .expect("query should compile for AGE")
        .statement;

    assert!(
        statement.contains("UNWIND $__v0 AS __age_p0"),
        "the fixture must use the alias that the fresh scan has to avoid: {statement}"
    );
    assert!(
        statement.contains("(__age_p1:Person) WHERE __age_p1.name = $__v1"),
        "the generated variable must not collide with an UNWIND alias: {statement}"
    );
}

#[test]
fn age_moves_inline_maps_inside_exists_subqueries() {
    let statement = age_statement(|builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let subquery = builder.subquery(|q| {
            q.node_var("a").to_types(vec!["KNOWS"]).node_with_props(
                Some("b"),
                vec!["Person"],
                vec![("name", LiteralValue::String("Bob".to_string()))],
            );
        });
        let exists = builder.exists_subquery(subquery);
        builder.where_expr(exists);
        builder.field("a", "name", Some("name"));
    });

    assert!(
        statement.contains("MATCH (a)-[:KNOWS]->(b:Person) WHERE b.name = $__v0"),
        "the subquery inline map must move to a WHERE inside the subquery: {statement}"
    );
    assert!(
        !statement.contains("{name:"),
        "AGE must not emit the subquery inline map: {statement}"
    );
}

#[test]
fn age_moves_inline_maps_inside_count_subqueries() {
    let statement = age_statement(|builder| {
        builder.match_node(Some("a"), vec!["Person"]);
        let subquery = builder.subquery(|q| {
            q.node_var("a").to_types(vec!["KNOWS"]).node_with_props(
                Some("b"),
                vec!["Person"],
                vec![("name", LiteralValue::String("Bob".to_string()))],
            );
        });
        let count = builder.count_subquery(subquery);
        builder.custom_expr(count, Some("friends"));
    });

    assert!(
        statement.contains("MATCH (a)-[:KNOWS]->(b:Person) WHERE b.name = $__v0"),
        "the COUNT subquery inline map must move to a WHERE inside the subquery: {statement}"
    );
    assert!(
        !statement.contains("{name:"),
        "AGE must not emit the COUNT subquery inline map: {statement}"
    );
}

#[test]
fn other_dialects_keep_inline_pattern_maps() {
    let cypher_family = "MATCH (p:Person {name: $__v0}) RETURN p.name AS name";
    let sql_pgq = "SELECT * FROM GRAPH_TABLE (graph_table MATCH (\"p\" IS \"Person\" WHERE \"p\".\"name\" = $__v0) COLUMNS (\"p\".\"name\" AS \"name\"))";
    let expected = [
        (Dialect::Cypher, cypher_family),
        (Dialect::Cypher25, cypher_family),
        (Dialect::FalkorDb, cypher_family),
        (Dialect::IsoGql, cypher_family),
        (Dialect::SqlPgq, sql_pgq),
        (Dialect::DuckPgq, sql_pgq),
    ];
    for (dialect, expected) in expected {
        let mut builder = QueryBuilder::new();
        builder
            .r#match()
            .node_with_props(
                Some("p"),
                vec!["Person"],
                vec![("name", LiteralValue::String("Alice".to_string()))],
            )
            .field("p", "name", Some("name"));
        let compiled = compile(builder, dialect.clone(), &CompileOptions::default())
            .unwrap_or_else(|error| panic!("{dialect:?} should compile: {error}"));
        assert_eq!(
            compiled.statement, expected,
            "{dialect:?} must keep the inline map unchanged"
        );
    }
}
