#![cfg(feature = "serde")]
//! Procedure calls in the ordered pipeline: builder, scope, optimizer, emitters
//! and Query Spec round-trips.
//!
//! A `CALL ... YIELD ...` that is the whole query keeps its standalone
//! `AstNode::ProcedureCall` root and its exact text. A call written before or
//! after other clauses now joins `QueryStatement.clauses` instead of dropping
//! them, and its yielded names enter scope for the following clauses.

use serde_json::Value;
use voyager_ogm::ErrorCode;
use voyager_ogm::ast::{AstNode, BinaryOp, ExecutionMode, QueryClause};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile};
use voyager_ogm::emitters::{AgeEmitter, CypherEmitter, IsoGqlEmitter, SqlPgqEmitter};
use voyager_ogm::spec::export::spec_from_ast;
use voyager_ogm::spec::{SpecCompileOptions, compile as compile_spec};
use voyager_ogm::visitor::AstVisitor;

fn cypher(builder: QueryBuilder) -> String {
    compile(builder, Dialect::Cypher, &CompileOptions::default())
        .expect("query compiles")
        .statement
}

fn statement_for(builder: QueryBuilder, dialect: Dialect) -> String {
    let options = match dialect {
        Dialect::SqlPgq | Dialect::DuckPgq => {
            CompileOptions::default().with_graph_name("graph_table")
        }
        Dialect::Age { .. } => CompileOptions::default().with_graph_name("age_graph"),
        _ => CompileOptions::default(),
    };
    compile(builder, dialect, &options)
        .expect("query compiles")
        .statement
}

#[test]
fn standalone_call_keeps_the_root_procedure_node_and_text() {
    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    let (arena, root) = builder.build();

    assert!(
        matches!(arena.get(root), Ok(AstNode::ProcedureCall { .. })),
        "a lone call must stay a standalone ProcedureCall root"
    );
    assert_eq!(
        CypherEmitter::new()
            .visit_query(&arena, root)
            .expect("emits")
            .statement,
        "CALL db.labels() YIELD label"
    );
    assert_eq!(
        IsoGqlEmitter::new()
            .visit_query(&arena, root)
            .expect("emits")
            .statement,
        "CALL db.labels() YIELD label"
    );
}

#[test]
fn call_arguments_and_execution_mode_are_unchanged() {
    let mut builder = QueryBuilder::new();
    let arg = builder.literal("idx");
    let k = builder.literal(3);
    builder.explain();
    builder.call_procedure("db.index.fulltext.queryNodes", vec![arg, k]);
    builder.yield_items(vec!["node AS n".to_string()]);
    let (arena, root) = builder.build();
    let compiled = CypherEmitter::new()
        .visit_query(&arena, root)
        .expect("emits");
    assert_eq!(
        compiled.statement,
        "EXPLAIN CALL db.index.fulltext.queryNodes($__v0, $__v1) YIELD node AS n"
    );
    assert_eq!(compiled.execution_mode, ExecutionMode::Explain);
}

#[test]
fn call_after_match_joins_the_pipeline() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.field("label", "", Some("label"));
    let (arena, root) = builder.build();
    let AstNode::QueryStatement { clauses, .. } = arena.get(root).expect("statement") else {
        panic!("expected a QueryStatement");
    };
    assert!(matches!(clauses[0], QueryClause::Match(_)));
    assert!(matches!(clauses[1], QueryClause::ProcedureCall(_)));
}

#[test]
fn pipeline_call_text_on_every_dialect_that_supports_it() {
    let build = || {
        let mut builder = QueryBuilder::new();
        builder.match_node(Some("p"), vec!["Person"]);
        builder.call_procedure("db.labels", vec![]);
        builder.yield_items(vec!["label".to_string()]);
        builder.field("p", "name", Some("name"));
        builder.field("label", "", Some("label"));
        builder
    };

    assert_eq!(
        statement_for(build(), Dialect::Cypher),
        "MATCH (p:Person) CALL db.labels() YIELD label RETURN p.name AS name, label AS label"
    );
    assert_eq!(
        statement_for(build(), Dialect::Cypher25),
        "MATCH (p:Person) CALL db.labels() YIELD label RETURN p.name AS name, label AS label"
    );
    assert_eq!(
        statement_for(build(), Dialect::FalkorDb),
        "MATCH (p:Person) CALL db.labels() YIELD label RETURN p.name AS name, label AS label"
    );
    assert_eq!(
        statement_for(build(), Dialect::IsoGql),
        "MATCH (p:Person) CALL db.labels() YIELD label RETURN p.name AS name, label AS label"
    );
    assert_eq!(
        statement_for(build(), Dialect::age("age_graph")),
        "SELECT * FROM cypher('age_graph', $$ MATCH (p:Person) CALL db.labels() YIELD label RETURN p.name AS name, label AS label $$) AS (\"name\" agtype, \"label\" agtype)"
    );
}

#[test]
fn age_standalone_call_text_matches_the_previous_wrapper() {
    let mut builder = QueryBuilder::new();
    builder.call_procedure("pg_catalog.pi", vec![]);
    builder.yield_items(vec!["pi".to_string()]);
    let (arena, root) = builder.build();
    assert!(
        matches!(arena.get(root), Ok(AstNode::ProcedureCall { .. })),
        "a lone call stays a standalone ProcedureCall root on age"
    );
    let compiled = AgeEmitter::new("age_graph")
        .visit_query(&arena, root)
        .expect("age wraps the call in cypher()");
    assert_eq!(
        compiled.statement,
        "SELECT * FROM cypher('age_graph', $$ CALL pg_catalog.pi() YIELD pi $$) AS (\"result\" agtype)"
    );
    assert!(compiled.parameters.is_empty());
}

#[test]
fn call_before_match_keeps_call_order() {
    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.match_node(Some("p"), vec!["Person"]);
    builder.field("p", "name", Some("name"));
    assert_eq!(
        cypher(builder),
        "CALL db.labels() YIELD label MATCH (p:Person) RETURN p.name AS name"
    );
}

#[test]
fn two_calls_in_one_pipeline_both_emit() {
    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.call_procedure("db.relationshipTypes", vec![]);
    builder.yield_items(vec!["relationshipType".to_string()]);
    builder.field("label", "", Some("label"));
    assert_eq!(
        cypher(builder),
        "CALL db.labels() YIELD label CALL db.relationshipTypes() YIELD relationshipType RETURN label AS label"
    );
}

#[test]
fn pipeline_call_columns_use_the_yielded_names() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label AS l".to_string()]);
    builder.field("l", "", Some("l"));
    let compiled =
        compile(builder, Dialect::Cypher, &CompileOptions::default()).expect("query compiles");
    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) CALL db.labels() YIELD label AS l RETURN l AS l"
    );
    let names: Vec<&str> = compiled
        .columns
        .iter()
        .map(|column| column.name.as_str())
        .collect();
    assert_eq!(names, vec!["l"]);
}

#[test]
fn where_after_call_filters_the_yielded_rows() {
    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.where_property("label", "", BinaryOp::Neq, "Archived");
    builder.field("label", "", Some("label"));
    let (arena, root) = builder.build();
    // The predicate becomes a linear filter right after the call, before RETURN.
    let AstNode::QueryStatement { clauses, .. } = arena.get(root).expect("statement") else {
        panic!("expected a QueryStatement");
    };
    assert!(matches!(clauses[0], QueryClause::ProcedureCall(_)));
    assert!(matches!(clauses[1], QueryClause::Linear(_)));
    assert!(matches!(clauses[2], QueryClause::Return(_)));
    assert_eq!(
        CypherEmitter::new()
            .visit_query(&arena, root)
            .expect("emits")
            .statement,
        "CALL db.labels() YIELD label WITH * WHERE label <> $__v0 RETURN label AS label"
    );
    assert_eq!(
        IsoGqlEmitter::new()
            .visit_query(&arena, root)
            .expect("emits")
            .statement,
        "CALL db.labels() YIELD label FILTER label <> $__v0 RETURN label AS label"
    );
}

#[test]
fn where_after_call_filters_before_a_mutation() {
    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.where_property("label", "", BinaryOp::Eq, "A");
    builder.create().node(Some("n"), vec!["Created"]);
    builder.field("label", "", Some("label"));
    let (arena, root) = builder.build();
    let AstNode::QueryStatement { clauses, .. } = arena.get(root).expect("statement") else {
        panic!("expected a QueryStatement");
    };
    assert!(matches!(clauses[0], QueryClause::ProcedureCall(_)));
    assert!(matches!(clauses[1], QueryClause::Linear(_)));
    assert!(matches!(clauses[2], QueryClause::Mutation(_)));
    assert!(matches!(clauses[3], QueryClause::Return(_)));
    assert_eq!(
        CypherEmitter::new()
            .visit_query(&arena, root)
            .expect("emits")
            .statement,
        "CALL db.labels() YIELD label WITH * WHERE label = $__v0 CREATE (n:Created) RETURN label AS label"
    );
    assert_eq!(
        IsoGqlEmitter::new()
            .visit_query(&arena, root)
            .expect("emits")
            .statement,
        "CALL db.labels() YIELD label FILTER label = $__v0 INSERT (n:Created) RETURN label AS label"
    );
}

#[test]
fn where_after_call_filters_only_that_call() {
    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.where_property("label", "", BinaryOp::Neq, "x");
    builder.call_procedure("db.relationshipTypes", vec![]);
    builder.yield_items(vec!["relationshipType".to_string()]);
    builder.field("label", "", Some("label"));
    assert_eq!(
        cypher(builder),
        "CALL db.labels() YIELD label WITH * WHERE label <> $__v0 CALL db.relationshipTypes() YIELD relationshipType RETURN label AS label"
    );
}

#[test]
fn call_where_filter_lands_right_after_the_call_before_every_following_clause() {
    let mut builders: Vec<(&str, QueryBuilder)> = Vec::new();

    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.where_property("label", "", BinaryOp::Eq, "A");
    builder.match_node(Some("n"), vec!["Person"]);
    builder.field("n", "name", Some("name"));
    builders.push(("MATCH", builder));

    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.where_property("label", "", BinaryOp::Eq, "A");
    builder.optional_match().node(Some("n"), vec!["Person"]);
    builder.field("label", "", Some("label"));
    builders.push(("OPTIONAL MATCH", builder));

    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.where_property("label", "", BinaryOp::Eq, "A");
    builder.unwind_param("batch", "row");
    builder.field("label", "", Some("label"));
    builders.push(("UNWIND", builder));

    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.where_property("label", "", BinaryOp::Eq, "A");
    builder.r#with().field("label", "", Some("label"));
    builder.r#return().field("label", "", Some("label"));
    builders.push(("WITH", builder));

    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.where_property("label", "", BinaryOp::Eq, "A");
    builder.match_node(Some("n"), vec!["Person"]);
    builder.set_property("n", "touched", true);
    builder.field("label", "", Some("label"));
    builders.push(("SET", builder));

    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.where_property("label", "", BinaryOp::Eq, "A");
    builder.match_node(Some("n"), vec!["Person"]);
    builder.delete(vec!["n"]);
    builders.push(("DELETE", builder));

    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.where_property("label", "", BinaryOp::Eq, "A");
    builder.match_node(Some("n"), vec!["Person"]);
    builder.remove_property("n", "touched");
    builder.field("label", "", Some("label"));
    builders.push(("REMOVE", builder));

    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.where_property("label", "", BinaryOp::Eq, "A");
    builder.load_csv("file:///rows.csv", true, "row");
    builder.field("label", "", Some("label"));
    builders.push(("LOAD CSV", builder));

    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.where_property("label", "", BinaryOp::Eq, "A");
    builder.call_procedure("db.relationshipTypes", vec![]);
    builder.yield_items(vec!["relationshipType".to_string()]);
    builder.field("label", "", Some("label"));
    builders.push(("a second CALL", builder));

    for (following, builder) in builders {
        let (arena, root) = builder
            .try_build()
            .unwrap_or_else(|error| panic!("query before {following} compiles: {error}"));
        let AstNode::QueryStatement { clauses, .. } = arena.get(root).expect("statement") else {
            panic!("expected a QueryStatement before {following}");
        };
        assert!(
            matches!(clauses[0], QueryClause::ProcedureCall(_)),
            "the call must stay first before {following}"
        );
        assert!(
            matches!(clauses[1], QueryClause::Linear(_)),
            "the call WHERE must land right after the call before {following}"
        );
    }
}

fn call_branch() -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.field("label", "", Some("name"));
    builder
}

fn match_branch(label: &str) -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec![label]);
    builder.field("p", "name", Some("name"));
    builder
}

#[test]
fn call_is_accepted_in_every_union_branch_position() {
    let mut first = call_branch();
    first.union(match_branch("Person"));
    assert_eq!(
        cypher(first),
        "CALL db.labels() YIELD label RETURN label AS name UNION MATCH (p:Person) RETURN p.name AS name"
    );

    let mut middle = match_branch("Person");
    middle.union(call_branch());
    middle.union(match_branch("Employee"));
    assert_eq!(
        cypher(middle),
        "MATCH (p:Person) RETURN p.name AS name UNION CALL db.labels() YIELD label RETURN label AS name UNION MATCH (p:Employee) RETURN p.name AS name"
    );

    let mut last = match_branch("Person");
    last.union(match_branch("Employee"));
    last.union(call_branch());
    assert_eq!(
        cypher(last),
        "MATCH (p:Person) RETURN p.name AS name UNION MATCH (p:Employee) RETURN p.name AS name UNION CALL db.labels() YIELD label RETURN label AS name"
    );

    let mut first_all = call_branch();
    first_all.union_all(match_branch("Person"));
    assert_eq!(
        cypher(first_all),
        "CALL db.labels() YIELD label RETURN label AS name UNION ALL MATCH (p:Person) RETURN p.name AS name"
    );
}

#[test]
fn call_where_cannot_read_a_name_bound_by_a_later_match() {
    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    let later = builder.prop("n", "age");
    let one = builder.literal(1);
    let predicate = builder.binary_expr(later, BinaryOp::Gt, one);
    builder.where_predicate(predicate);
    builder.match_node(Some("n"), vec!["Person"]);
    builder.field("n", "name", Some("name"));
    let error = builder.try_build().expect_err("n is bound later");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("not in scope"), "{error}");
}

#[test]
fn terminal_call_after_another_clause_is_rejected_on_every_dialect() {
    let dialects = [
        Dialect::Cypher,
        Dialect::Cypher25,
        Dialect::FalkorDb,
        Dialect::IsoGql,
        Dialect::age("age_graph"),
    ];
    for dialect in dialects {
        let mut builder = QueryBuilder::new();
        builder.match_node(Some("p"), vec!["Person"]);
        builder.call_procedure("db.labels", vec![]);
        builder.yield_items(vec!["label".to_string()]);
        let options = match dialect {
            Dialect::Age { .. } => CompileOptions::default().with_graph_name("age_graph"),
            _ => CompileOptions::default(),
        };
        let error = compile(builder, dialect.clone(), &options)
            .expect_err("a pipeline must not end with CALL");
        assert_eq!(error.code(), ErrorCode::InvalidClause, "{dialect:?}");
        assert!(error.to_string().contains("ends with CALL"), "{error}");
    }
}

#[test]
fn call_with_where_and_no_return_is_rejected() {
    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.where_property("label", "", BinaryOp::Eq, "A");
    let error = builder
        .try_build()
        .expect_err("CALL + filter needs a RETURN");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("ends with CALL"), "{error}");
}

#[test]
fn dangling_modifiers_after_a_call_are_rejected() {
    type ApplyModifier = fn(&mut QueryBuilder);
    let cases: [(&str, ApplyModifier); 4] = [
        ("ORDER BY", |builder| {
            let key = builder.ident("label");
            builder.order_by(key, true);
        }),
        ("SKIP", |builder| {
            builder.skip(2);
        }),
        ("LIMIT", |builder| {
            builder.limit(5);
        }),
        ("DISTINCT", |builder| {
            builder.distinct(true);
        }),
    ];
    for (modifier, apply) in cases {
        let mut builder = QueryBuilder::new();
        builder.call_procedure("db.labels", vec![]);
        builder.yield_items(vec!["label".to_string()]);
        apply(&mut builder);
        let error = builder.try_build().expect_err("no RETURN consumes it");
        assert_eq!(error.code(), ErrorCode::InvalidClause, "{modifier}");
        assert!(error.to_string().contains(modifier), "{error}");
    }

    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.r#return();
    let error = builder.try_build().expect_err("RETURN needs a projection");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("projection"), "{error}");
}

#[test]
fn a_return_consumes_the_modifiers_after_a_call() {
    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.limit(5);
    builder.field("label", "", Some("label"));
    assert_eq!(
        cypher(builder),
        "CALL db.labels() YIELD label RETURN label AS label LIMIT 5"
    );
}

#[test]
fn yield_after_return_is_rejected() {
    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.field("label", "", Some("label"));
    builder.r#return();
    builder.yield_items(vec!["label AS l".to_string()]);
    let error = builder.try_build().expect_err("YIELD after RETURN");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("YIELD after RETURN"), "{error}");
}

#[test]
fn duplicate_yield_output_names_are_rejected() {
    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string(), "label".to_string()]);
    let error = builder.try_build().expect_err("duplicate output name");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(
        error.to_string().contains("duplicate yield output name"),
        "{error}"
    );

    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec![
        "label AS l".to_string(),
        "relationshipType AS l".to_string(),
    ]);
    let error = builder.try_build().expect_err("duplicate alias");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(
        error.to_string().contains("duplicate yield output name"),
        "{error}"
    );
}

#[test]
fn yield_output_name_colliding_with_an_earlier_binding_is_rejected() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("label"), vec!["Person"]);
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.field("label", "", Some("label"));
    let error = builder
        .try_build()
        .expect_err("the bound label cannot be redeclared by YIELD");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("already bound"), "{error}");
    assert!(error.to_string().contains("label"), "{error}");

    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label AS p".to_string()]);
    builder.field("p", "", Some("p"));
    let error = builder
        .try_build()
        .expect_err("the alias cannot redeclare the bound p");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("already bound"), "{error}");

    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.call_procedure("db.relationshipTypes", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.field("label", "", Some("label"));
    let error = builder
        .try_build()
        .expect_err("the second call cannot redeclare the first yield");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("already bound"), "{error}");
}

#[test]
fn yield_items_require_single_ascii_space_separators() {
    for payload in [
        " label",
        "label ",
        "label  AS l",
        "label\tAS\tl",
        "label\nAS\nl",
        "label AS  l",
    ] {
        let mut builder = QueryBuilder::new();
        builder.call_procedure("db.labels", vec![]);
        builder.yield_items(vec![payload.to_string()]);
        let error = compile(builder, Dialect::Cypher, &CompileOptions::default())
            .expect_err("the separator is not a single ASCII space");
        assert_eq!(error.code(), ErrorCode::InvalidClause, "{payload:?}");
    }
}

#[test]
fn yielded_names_are_in_scope_and_unyielded_names_are_not() {
    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label AS l".to_string()]);
    let ident = builder.ident("l");
    builder.select_expr(ident, Some("l"));
    assert!(builder.try_build().is_ok());

    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label AS l".to_string()]);
    let ident = builder.ident("label");
    builder.select_expr(ident, Some("label"));
    let error = builder.try_build().expect_err("label was not yielded");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("not in scope"), "{error}");
}

#[test]
fn earlier_bindings_stay_visible_after_a_call() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.field("p", "name", Some("name"));
    builder.field("label", "", Some("label"));
    assert!(builder.try_build().is_ok());
}

#[test]
fn standalone_call_arguments_cannot_read_a_name() {
    let mut builder = QueryBuilder::new();
    let ident = builder.ident("p");
    builder.call_procedure("db.labels", vec![ident]);
    let error = builder.try_build().expect_err("no preceding binding");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("CALL argument"), "{error}");
}

#[test]
fn call_after_return_is_rejected() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    builder.r#return();
    builder.field("p", "name", Some("name"));
    builder.call_procedure("db.labels", vec![]);
    let error = builder.try_build().expect_err("CALL after RETURN");
    assert_eq!(error.code(), ErrorCode::InvalidClause);
    assert!(error.to_string().contains("CALL after RETURN"), "{error}");
}

#[test]
fn sql_pgq_and_duck_pgq_refuse_procedure_calls() {
    for (dialect, mut emitter) in [
        (
            "sql_pgq",
            Box::new(SqlPgqEmitter::new("graph_table")) as Box<dyn AstVisitor>,
        ),
        (
            "duck_pgq",
            Box::new(SqlPgqEmitter::new("graph_table").for_duckpgq()) as Box<dyn AstVisitor>,
        ),
    ] {
        let mut builder = QueryBuilder::new();
        builder.call_procedure("db.labels", vec![]);
        builder.yield_items(vec!["label".to_string()]);
        let (arena, root) = builder.build();
        let error = emitter
            .visit_query(&arena, root)
            .expect_err("standalone call must be refused");
        assert_eq!(error.code(), ErrorCode::UnsupportedFeature, "{dialect}");

        let mut builder = QueryBuilder::new();
        builder.match_node(Some("p"), vec!["Person"]);
        builder.call_procedure("db.labels", vec![]);
        builder.yield_items(vec!["label".to_string()]);
        builder.field("label", "", Some("label"));
        let (arena, root) = builder.build();
        let error = emitter
            .visit_query(&arena, root)
            .expect_err("pipeline call must be refused");
        assert_eq!(
            error.code(),
            ErrorCode::UnsupportedFeature,
            "{dialect} pipeline"
        );
    }
}

#[test]
fn call_is_a_predicate_pushdown_barrier() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    builder.where_property("p", "age", BinaryOp::Gt, 21);
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    builder.match_node(Some("q"), vec!["Person"]);
    builder.field("p", "name", Some("name"));
    builder.field("q", "name", Some("name"));
    builder.field("label", "", Some("label"));
    let (mut arena, root) = builder.build();
    let optimizer = voyager_ogm::AstOptimizer::new(voyager_ogm::OptimizationLevel::Aggressive);
    optimizer
        .optimize(&mut arena, root)
        .expect("optimizer runs");
    let AstNode::QueryStatement { clauses, .. } = arena.get(root).expect("statement") else {
        panic!("expected a QueryStatement");
    };
    // The predicate stays on the first MATCH; it never moves past the call.
    let QueryClause::Match(first) = clauses[0] else {
        panic!("first clause is a MATCH");
    };
    let AstNode::MatchClause { where_clause, .. } = arena.get(first).expect("match") else {
        panic!("expected a match clause");
    };
    assert!(where_clause.is_some());
    let QueryClause::Match(second) = clauses[2] else {
        panic!("third clause is a MATCH");
    };
    let AstNode::MatchClause { where_clause, .. } = arena.get(second).expect("match") else {
        panic!("expected a match clause");
    };
    assert!(where_clause.is_none());
}

#[test]
fn procedure_call_arguments_are_folded() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let left = builder.literal(1);
    let right = builder.literal(2);
    let sum = builder.binary_expr(left, BinaryOp::Add, right);
    builder.call_procedure("db.labels", vec![sum]);
    builder.yield_items(vec!["label".to_string()]);
    builder.field("label", "", Some("label"));
    let (mut arena, root) = builder.try_build().expect("valid pipeline");
    let optimizer = voyager_ogm::AstOptimizer::new(voyager_ogm::OptimizationLevel::Standard);
    optimizer
        .optimize(&mut arena, root)
        .expect("optimizer runs");
    let AstNode::QueryStatement { clauses, .. } = arena.get(root).expect("statement") else {
        panic!("expected a QueryStatement");
    };
    let QueryClause::ProcedureCall(call) = clauses[1] else {
        panic!("second clause is the call");
    };
    let AstNode::ProcedureCall { arguments, .. } = arena.get(call).expect("call") else {
        panic!("expected a procedure call clause");
    };
    let AstNode::Literal(value) = arena.get(arguments[0]).expect("argument") else {
        panic!("the argument should be folded to a literal");
    };
    assert_eq!(value, &voyager_ogm::LiteralValue::Int64(3));
}

#[test]
fn root_call_exports_and_reimports_byte_identically() {
    let mut builder = QueryBuilder::new();
    builder.call_procedure("db.labels", vec![]);
    builder.yield_items(vec!["label".to_string()]);
    let (arena, root) = builder.build();
    let spec = spec_from_ast(&arena, root).expect("root call exports");
    let json = spec.to_json_value();
    assert_eq!(json["call"]["name"], Value::String("db.labels".to_string()));
    assert_eq!(json["call"]["yield"], serde_json::json!(["label"]));
    assert_eq!(json["call"]["arguments"], serde_json::json!([]));

    let compiled = compile_spec(&json, "cypher", &SpecCompileOptions::default())
        .expect("exported call compiles");
    assert_eq!(compiled.compiled.statement, "CALL db.labels() YIELD label");
}

#[test]
fn pipeline_call_exports_round_trip_and_keeps_parameters() {
    let mut builder = QueryBuilder::new();
    let index = builder.literal("idx");
    let query = builder.literal("hello");
    builder.call_procedure("db.index.fulltext.queryNodes", vec![index, query]);
    builder.yield_items(vec!["node AS n".to_string()]);
    let (arena, root) = builder.build();
    let spec = spec_from_ast(&arena, root).expect("root call exports");
    let json = spec.to_json_value();
    assert_eq!(
        json["call"]["arguments"],
        serde_json::json!([["lit", "idx"], ["lit", "hello"]])
    );

    let original = compile_spec(&json, "cypher", &SpecCompileOptions::default())
        .expect("exported call compiles");
    assert_eq!(
        original.compiled.statement,
        "CALL db.index.fulltext.queryNodes($__v0, $__v1) YIELD node AS n"
    );
    assert_eq!(
        original.compiled.parameters.get("__v0"),
        Some(&voyager_ogm::LiteralValue::String("idx".to_string()))
    );
}

#[test]
fn invalid_call_documents_report_the_exact_pointer() {
    let cases = [
        (
            serde_json::json!({"spec_version": 1, "call": {"name": "a;b"}}),
            "/call/name",
        ),
        (
            serde_json::json!({"spec_version": 1, "call": {"name": "db.labels", "yield": ["a AS b AS c"]}}),
            "/call/yield/0",
        ),
        (
            serde_json::json!({"spec_version": 1, "call": {"name": "db.labels", "args": []}}),
            "/call/args",
        ),
        (
            serde_json::json!({
                "spec_version": 1,
                "call": {"name": "db.labels"},
                "matches": [{"paths": [[["node", "p", ["Person"]]]]}]
            }),
            "/matches",
        ),
        (
            serde_json::json!({
                "spec_version": 1,
                "pipeline": [
                    {"call": {"name": "db.labels", "yield": ["label AS l"]}},
                    {"return": {"projections": [["expr", ["ident", "label"], null]]}}
                ]
            }),
            "/pipeline/1/return/projections/0/1/1",
        ),
    ];
    for (document, pointer) in cases {
        let error = compile_spec(&document, "cypher", &SpecCompileOptions::default())
            .expect_err("document must be rejected");
        assert_eq!(error.code(), ErrorCode::InvalidSpec, "{document}");
        assert_eq!(error.path(), Some(pointer), "{document}");
    }
}

#[test]
fn invalid_procedure_call_can_never_reach_statement_text() {
    let payloads = [
        "a$$b", "a`b", "a\"b", "a\\b", "a\nb", "a;b", "a//b", "a}b", "a b", "", ".x", "x.",
    ];
    for payload in payloads {
        let mut builder = QueryBuilder::new();
        builder.call_procedure(payload, vec![]);
        let (arena, root) = builder.build();
        let error = CypherEmitter::new()
            .visit_query(&arena, root)
            .expect_err("procedure name must be rejected");
        assert_eq!(error.code(), ErrorCode::InvalidClause, "{payload:?}");

        let mut builder = QueryBuilder::new();
        builder.call_procedure("db.labels", vec![]);
        builder.yield_items(vec![payload.to_string()]);
        let (arena, root) = builder.build();
        let error = CypherEmitter::new()
            .visit_query(&arena, root)
            .expect_err("yield item must be rejected");
        assert_eq!(error.code(), ErrorCode::InvalidClause, "{payload:?}");
    }
}

#[test]
fn call_spec_compiles_on_every_dialect_that_supports_it() {
    let document = serde_json::json!({
        "spec_version": 1,
        "pipeline": [
            {"match": {"paths": [[["node", "p", ["Person"]]]]}},
            {"call": {"name": "db.labels", "yield": ["label"]}},
            {"return": {"projections": [["expr", ["ident", "label"], null]]}}
        ]
    });
    let cypher =
        compile_spec(&document, "cypher", &SpecCompileOptions::default()).expect("cypher compiles");
    assert_eq!(
        cypher.compiled.statement,
        "MATCH (p:Person) CALL db.labels() YIELD label RETURN label"
    );
    let age = compile_spec(&document, "age", &SpecCompileOptions::default())
        .expect("age compiles the call inside cypher()");
    assert_eq!(
        age.compiled.statement,
        "SELECT * FROM cypher('age_graph', $$ MATCH (p:Person) CALL db.labels() YIELD label RETURN label $$) AS (\"label\" agtype)"
    );
    for dialect in ["sql_pgq", "duck_pgq"] {
        let error = compile_spec(&document, dialect, &SpecCompileOptions::default())
            .expect_err("no procedure call on this dialect");
        assert_eq!(error.code(), ErrorCode::UnsupportedFeature, "{dialect}");
    }
}
