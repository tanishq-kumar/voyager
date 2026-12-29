#![cfg(feature = "serde")]
//! `UNION` / `UNION ALL` builder, validation, and dialect lowering tests.

use voyager_ogm::ast::{
    AggregationFunc, AstNode, BinaryOp, ExecutionMode, PathMode, ProjectionItem,
};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile};
use voyager_ogm::error::Error;

fn branch(label: &str) -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p"), vec![label])
        .where_property("p", "age", BinaryOp::Gt, 20)
        .field("p", "name", Some("name"));
    builder
}

fn combined(all: bool) -> QueryBuilder {
    let mut left = branch("Person");
    if all {
        left.union_all(branch("Employee"));
    } else {
        left.union(branch("Employee"));
    }
    left
}

fn ordered_union() -> QueryBuilder {
    let mut left = branch("Person");
    left.union(branch("Employee"));
    let output = left.ident("name");
    left.order_by(output, true).limit(2);
    left
}

#[test]
fn union_all_emits_each_cypher_dialect() {
    let expected = "MATCH (p:Person) WHERE p.age > $__v0 RETURN p.name AS name UNION ALL MATCH (p:Employee) WHERE p.age > $__v1 RETURN p.name AS name";
    for dialect in [
        Dialect::Cypher,
        Dialect::Cypher25,
        Dialect::FalkorDb,
        Dialect::IsoGql,
    ] {
        let compiled = compile(combined(true), dialect.clone(), &CompileOptions::default())
            .unwrap_or_else(|error| panic!("{dialect:?}: {error:?}"));
        assert_eq!(compiled.statement, expected, "{dialect:?}");
        assert_eq!(compiled.parameters.len(), 2, "{dialect:?}");
        assert!(compiled.parameters.contains_key("__v0"), "{dialect:?}");
        assert!(compiled.parameters.contains_key("__v1"), "{dialect:?}");
        assert_eq!(compiled.columns.len(), 1, "{dialect:?}");
        assert_eq!(compiled.columns[0].name, "name", "{dialect:?}");
    }
}

#[test]
fn union_emits_each_cypher_dialect() {
    let expected = "MATCH (p:Person) WHERE p.age > $__v0 RETURN p.name AS name UNION MATCH (p:Employee) WHERE p.age > $__v1 RETURN p.name AS name";
    for dialect in [
        Dialect::Cypher,
        Dialect::Cypher25,
        Dialect::FalkorDb,
        Dialect::IsoGql,
    ] {
        let compiled = compile(combined(false), dialect.clone(), &CompileOptions::default())
            .unwrap_or_else(|error| panic!("{dialect:?}: {error:?}"));
        assert_eq!(compiled.statement, expected, "{dialect:?}");
    }
}

#[test]
fn union_emits_apache_age_as_one_wrapped_cypher_call() {
    let expected = "SELECT * FROM cypher('age_graph', $$ MATCH (p:Person) WHERE p.age > $__v0 RETURN p.name AS name UNION ALL MATCH (p:Employee) WHERE p.age > $__v1 RETURN p.name AS name $$, %s) AS (\"name\" agtype)";
    let compiled = compile(
        combined(true),
        Dialect::age("age_graph"),
        &CompileOptions::default(),
    )
    .expect("AGE union should compile");
    assert_eq!(compiled.statement, expected);
    assert_eq!(compiled.parameters.len(), 2);
}

#[test]
fn union_emits_sql_pgq_and_duck_pgq_as_sql_union() {
    let expected = "SELECT * FROM GRAPH_TABLE (graph_table MATCH (\"p\" IS \"Person\") WHERE \"p\".\"age\" > $__v0 COLUMNS (\"p\".\"name\" AS \"name\")) UNION SELECT * FROM GRAPH_TABLE (graph_table MATCH (\"p\" IS \"Employee\") WHERE \"p\".\"age\" > $__v1 COLUMNS (\"p\".\"name\" AS \"name\"))";
    for dialect in [Dialect::SqlPgq, Dialect::DuckPgq] {
        let compiled = compile(combined(false), dialect.clone(), &CompileOptions::default())
            .unwrap_or_else(|error| panic!("{dialect:?}: {error:?}"));
        assert_eq!(compiled.statement, expected, "{dialect:?}");
        assert_eq!(compiled.parameters.len(), 2, "{dialect:?}");
    }
}

#[test]
fn whole_union_pagination_is_rejected_on_open_cypher_and_falkordb() {
    for (dialect, expected_name) in [(Dialect::Cypher, "cypher"), (Dialect::FalkorDb, "falkordb")] {
        let error = compile(ordered_union(), dialect.clone(), &CompileOptions::default())
            .expect_err("openCypher cannot order the combined union without a subquery");
        match error {
            Error::UnsupportedFeature {
                dialect: name,
                feature,
            } => {
                assert_eq!(name, expected_name);
                assert!(
                    feature.contains("whole-UNION ORDER BY/SKIP/LIMIT"),
                    "{feature}"
                );
            }
            other => panic!("expected UnsupportedFeature for {dialect:?}, got {other:?}"),
        }
    }
}

#[test]
fn whole_union_pagination_uses_cypher_25_next_return() {
    let compiled = compile(
        ordered_union(),
        Dialect::Cypher25,
        &CompileOptions::default(),
    )
    .expect("cypher_25 union pagination should compile");
    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) WHERE p.age > $__v0 RETURN p.name AS name UNION MATCH (p:Employee) WHERE p.age > $__v1 RETURN p.name AS name NEXT RETURN name ORDER BY name ASC LIMIT 2"
    );
}

#[test]
fn whole_union_pagination_is_outer_sql_on_age_and_pgq() {
    let age = compile(
        ordered_union(),
        Dialect::age("age_graph"),
        &CompileOptions::default(),
    )
    .expect("AGE outer pagination should compile");
    assert_eq!(
        age.statement,
        "SELECT * FROM cypher('age_graph', $$ MATCH (p:Person) WHERE p.age > $__v0 RETURN p.name AS name UNION MATCH (p:Employee) WHERE p.age > $__v1 RETURN p.name AS name $$, %s) AS (\"name\" agtype) ORDER BY \"name\" ASC LIMIT 2"
    );

    for dialect in [Dialect::SqlPgq, Dialect::DuckPgq] {
        let compiled = compile(ordered_union(), dialect.clone(), &CompileOptions::default())
            .expect("SQL/PGQ outer pagination should compile");
        assert!(
            compiled
                .statement
                .ends_with("UNION SELECT * FROM GRAPH_TABLE (graph_table MATCH (\"p\" IS \"Employee\") WHERE \"p\".\"age\" > $__v1 COLUMNS (\"p\".\"name\" AS \"name\")) ORDER BY \"name\" ASC NULLS LAST LIMIT 2"),
            "{dialect:?}: {}",
            compiled.statement
        );
    }
}

#[test]
fn whole_union_pagination_uses_iso_gql_next_return() {
    let compiled = compile(ordered_union(), Dialect::IsoGql, &CompileOptions::default())
        .expect("ISO GQL union pagination should compile");
    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) WHERE p.age > $__v0 RETURN p.name AS name UNION MATCH (p:Employee) WHERE p.age > $__v1 RETURN p.name AS name NEXT RETURN name ORDER BY name ASC LIMIT 2"
    );
}

#[test]
fn per_branch_pagination_is_parenthesized_in_sql_pgq() {
    fn paginated(label: &str) -> QueryBuilder {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("p"), vec![label])
            .field("p", "name", Some("name"))
            .order_by_property("p", "age", true)
            .limit(2);
        builder
    }
    let mut query = paginated("Person");
    query.union_all(paginated("Employee"));
    let compiled = compile(query, Dialect::SqlPgq, &CompileOptions::default())
        .expect("per-branch pagination should compile");
    assert!(
        compiled.statement.starts_with("(SELECT "),
        "{}",
        compiled.statement
    );
    assert!(
        compiled.statement.contains(") UNION ALL (SELECT "),
        "{}",
        compiled.statement
    );
    assert!(
        compiled
            .statement
            .ends_with("ORDER BY \"_ord_0\" ASC NULLS LAST LIMIT 2)"),
        "{}",
        compiled.statement
    );
}

#[test]
fn explain_prefix_is_emitted_once_for_a_union() {
    let mut left = branch("Person");
    left.explain();
    left.union_all(branch("Employee"));
    let compiled = compile(left.clone(), Dialect::Cypher, &CompileOptions::default())
        .expect("EXPLAIN union should compile");
    assert_eq!(compiled.statement.matches("EXPLAIN").count(), 1);
    assert!(compiled.statement.starts_with("EXPLAIN "));
    let compiled = compile(left, Dialect::SqlPgq, &CompileOptions::default())
        .expect("EXPLAIN SQL/PGQ union should compile");
    assert_eq!(compiled.statement.matches("EXPLAIN").count(), 1);
    assert!(compiled.statement.starts_with("EXPLAIN "));
}

#[test]
fn distinct_after_union_is_rejected() {
    let mut query = combined(false);
    query.distinct(true);
    let error = query
        .try_build()
        .expect_err("DISTINCT after UNION should be rejected");
    assert!(matches!(error, Error::InvalidClause(_)), "{error:?}");
    let message = error.to_string();
    assert!(
        message.contains("DISTINCT after UNION is not supported"),
        "message should explain the rejected modifier: {message}"
    );
}

#[test]
fn spec_export_round_trips_a_union() {
    for all in [false, true] {
        let (arena, root) = combined(all).build();
        let exported = voyager_ogm::spec::export::spec_from_ast(&arena, root)
            .expect("union spec export should succeed");
        let document = exported.to_json_value();
        let key = if all { "union_all" } else { "union" };
        assert!(document[key].is_array(), "{document}");
        assert_eq!(
            document[key].as_array().map(Vec::len),
            Some(2),
            "{document}"
        );
        let builder = voyager_ogm::spec::build_query(&document).expect("exported union builds");
        let re_exported = {
            let (arena, root) = builder.try_build().expect("exported union builds an AST");
            voyager_ogm::spec::export::spec_from_ast(&arena, root).expect("re-export")
        };
        let compiled = voyager_ogm::spec::compile(
            &re_exported.to_json_value(),
            "cypher",
            &voyager_ogm::spec::SpecCompileOptions::default(),
        )
        .expect("re-exported union compiles");
        let expected = compile(combined(all), Dialect::Cypher, &CompileOptions::default())
            .expect("fluent union compiles");
        assert_eq!(compiled.compiled.statement, expected.statement);
    }
}

#[test]
fn spec_export_round_trips_an_ordered_union_with_root_execution_mode() {
    let mut query = ordered_union();
    query.explain();
    let expected = compile(query.clone(), Dialect::Cypher25, &CompileOptions::default())
        .expect("ordered union should compile");
    let (arena, root) = query.build();
    let exported = voyager_ogm::spec::export::spec_from_ast(&arena, root)
        .expect("ordered union export should succeed");
    let document = exported.to_json_value();
    assert_eq!(
        document["order_by"],
        serde_json::json!([[["ident", "name"], true]])
    );
    assert_eq!(document["limit"], serde_json::json!(2));
    assert_eq!(document["execution_mode"], serde_json::json!("explain"));
    let compiled = voyager_ogm::spec::compile(
        &document,
        "cypher_25",
        &voyager_ogm::spec::SpecCompileOptions::default(),
    )
    .expect("re-exported ordered union compiles");
    assert_eq!(compiled.compiled.statement, expected.statement);
}

#[test]
fn union_order_by_rejects_a_property_expression() {
    let mut query = combined(false);
    let expression = query.prop("name", "length");
    query.order_by(expression, true);
    let error = query
        .try_build()
        .expect_err("a whole-union property expression must be rejected");
    assert!(matches!(error, Error::InvalidClause(_)), "{error:?}");
    assert!(error.to_string().contains("output column"), "{error}");
}

#[test]
fn order_by_property_with_empty_property_builds_an_identifier() {
    let mut query = combined(false);
    query.order_by_property("name", "", true).limit(2);
    let compiled = compile(query.clone(), Dialect::Cypher25, &CompileOptions::default())
        .expect("a bare output column should order the whole union");
    assert!(
        compiled
            .statement
            .ends_with("NEXT RETURN name ORDER BY name ASC LIMIT 2"),
        "{}",
        compiled.statement
    );
    let (arena, root) = query.build();
    let exported = voyager_ogm::spec::export::spec_from_ast(&arena, root)
        .expect("ordered union export should succeed");
    assert_eq!(
        exported.to_json_value()["order_by"],
        serde_json::json!([[["ident", "name"], true]])
    );
}

#[test]
fn union_rejects_a_branch_after_whole_union_pagination() {
    let mut query = combined(false);
    let output = query.ident("name");
    query.order_by(output, true).limit(1);
    query.union(branch("Manager"));
    let error = query
        .try_build()
        .expect_err("a branch after whole-union pagination must be rejected");
    assert!(matches!(error, Error::InvalidClause(_)), "{error:?}");
    assert!(
        error
            .to_string()
            .contains("already has its own ORDER BY/SKIP/LIMIT"),
        "{error}"
    );
}

fn property_branch(variable: &str) -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some(variable), vec!["Person"])
        .field(variable, "name", None::<String>);
    builder
}

fn computed_branch(variable: &str) -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some(variable), vec!["Person"]);
    let age = builder.prop(variable, "age");
    let one = builder.literal(1i64);
    let expression = builder.binary_expr(age, BinaryOp::Add, one);
    builder.select_expr(expression, None::<String>);
    builder
}

fn bare_variable_branch(label: &str) -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec![label]);
    let variable = builder.ident("p");
    builder.select_expr(variable, None::<String>);
    builder
}

fn duplicate_column_branch() -> QueryBuilder {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p"), vec!["Person"])
        .field("p", "name", Some("name"))
        .field("p", "age", Some("name"));
    builder
}

fn assert_projection_after_union(query: QueryBuilder) {
    let error = query
        .try_build()
        .expect_err("a projection after UNION must be rejected");
    assert!(matches!(error, Error::InvalidClause(_)), "{error:?}");
    let message = error.to_string();
    assert!(
        message.contains("projections after UNION are not supported"),
        "message should reject the late projection: {message}"
    );
}

#[test]
fn union_rejects_branches_with_different_property_variables() {
    let mut left = property_branch("p");
    left.union(property_branch("q"));
    let error = left
        .try_build()
        .expect_err("different emitted column names must be rejected");
    assert!(matches!(error, Error::InvalidClause(_)), "{error:?}");
    let message = error.to_string();
    assert!(
        message.contains("UNION branch 2 column 1 is 'q.name', expected 'p.name'"),
        "message should name the branch, position and both names: {message}"
    );
    assert!(
        message.contains("alias"),
        "message should hint at aliases: {message}"
    );
}

#[test]
fn union_rejects_branches_with_different_computed_expressions() {
    let mut left = computed_branch("p");
    left.union(computed_branch("q"));
    let error = left
        .try_build()
        .expect_err("different rendered expressions must be rejected");
    assert!(matches!(error, Error::InvalidClause(_)), "{error:?}");
    let message = error.to_string();
    assert!(
        message.contains("UNION branch 2 column 1 is 'q.age + 1', expected 'p.age + 1'"),
        "message should name the branch, position and both expressions: {message}"
    );
    assert!(
        message.contains("alias"),
        "message should hint at aliases: {message}"
    );
}

#[test]
fn whole_union_pagination_requires_aliases_on_cypher_25_and_iso_gql() {
    for dialect in [Dialect::Cypher25, Dialect::IsoGql] {
        let mut left = property_branch("p");
        left.union(property_branch("p"));
        left.limit(1);
        let error = compile(left, dialect.clone(), &CompileOptions::default())
            .expect_err("NEXT RETURN needs aliased projections");
        assert!(
            matches!(error, Error::InvalidClause(_)),
            "{dialect:?}: {error:?}"
        );
        let message = error.to_string();
        assert!(
            message.contains("needs an alias"),
            "{dialect:?} message should ask for an alias: {message}"
        );
        assert!(
            message.contains("NEXT RETURN") && message.contains("p.name"),
            "{dialect:?} message should name NEXT RETURN and the projection: {message}"
        );
    }
}

#[test]
fn whole_union_pagination_accepts_bare_variables_without_aliases() {
    let mut left = bare_variable_branch("Person");
    left.union(bare_variable_branch("Employee"));
    left.limit(1);
    let compiled = compile(left, Dialect::Cypher25, &CompileOptions::default())
        .expect("a bare variable may be projected without an alias");
    assert!(
        compiled.statement.ends_with("NEXT RETURN p LIMIT 1"),
        "{}",
        compiled.statement
    );
}

#[test]
fn age_rejects_parameterised_whole_union_pagination() {
    for use_limit in [true, false] {
        let mut query = combined(false);
        if use_limit {
            query.limit_param("n");
        } else {
            query.skip_param("n");
        }
        let error = compile(query, Dialect::age("age_graph"), &CompileOptions::default())
            .expect_err("AGE cannot bind a Cypher parameter in outer SQL pagination");
        match error {
            Error::UnsupportedFeature { dialect, feature } => {
                assert_eq!(dialect, "age");
                assert!(
                    feature.contains("parameterised whole-UNION SKIP/LIMIT"),
                    "{feature}"
                );
                assert!(feature.contains("literal"), "{feature}");
            }
            other => panic!("expected UnsupportedFeature, got {other:?}"),
        }
    }
}

#[test]
fn projections_after_union_are_rejected() {
    let mut field = combined(false);
    field.field("p", "age", Some("age"));
    assert_projection_after_union(field);

    let mut select_property = combined(false);
    select_property.select_property("p", "age", Some("age"));
    assert_projection_after_union(select_property);

    let mut select_expr = combined(false);
    let expression = select_expr.ident("age");
    select_expr.select_expr(expression, Some("age"));
    assert_projection_after_union(select_expr);

    let mut custom_expr = combined(false);
    let expression = custom_expr.ident("age");
    custom_expr.custom_expr(expression, Some("age"));
    assert_projection_after_union(custom_expr);

    let mut select_aggregate = combined(false);
    let expression = select_aggregate.ident("age");
    select_aggregate.select_aggregate(expression, AggregationFunc::Count, Some("count"));
    assert_projection_after_union(select_aggregate);

    let mut select_property_aggregate = combined(false);
    select_property_aggregate.select_property_aggregate(
        "p",
        "age",
        AggregationFunc::Avg,
        Some("average"),
    );
    assert_projection_after_union(select_property_aggregate);

    let mut select = combined(false);
    let expression = select.ident("age");
    select.select(vec![ProjectionItem {
        expression,
        alias: Some("age".to_string()),
        aggregation: None,
        is_wildcard: false,
    }]);
    assert_projection_after_union(select);

    let mut project = combined(false);
    project.project(vec![]);
    assert_projection_after_union(project);
}

#[test]
fn union_rejects_duplicate_output_column_names() {
    let mut left = duplicate_column_branch();
    left.union(duplicate_column_branch());
    let error = left
        .try_build()
        .expect_err("duplicate union output names must be rejected");
    assert!(matches!(error, Error::InvalidClause(_)), "{error:?}");
    let message = error.to_string();
    assert!(
        message.contains("duplicate output column name 'name'"),
        "message should name the duplicate column: {message}"
    );
}

#[test]
fn union_rejects_an_invalid_pagination_parameter_name() {
    let mut query = combined(false);
    query.limit_param("bad-name");
    let error = compile(query, Dialect::Cypher, &CompileOptions::default())
        .expect_err("an invalid pagination parameter must be rejected");
    assert!(matches!(error, Error::InvalidClause(_)), "{error:?}");
    assert!(
        error.to_string().contains("Invalid parameter name"),
        "{error}"
    );
}

#[test]
fn sql_pgq_rejects_a_single_branch_union() {
    let (mut arena, query) = {
        let builder = branch("Person");
        builder.build()
    };
    let root = arena.alloc(AstNode::UnionStatement {
        execution_mode: ExecutionMode::Normal,
        queries: vec![query],
        all: false,
        order_by: Vec::new(),
        skip: None,
        limit: None,
    });
    let error = compile((&arena, root), Dialect::SqlPgq, &CompileOptions::default())
        .expect_err("a hand-built single-branch union must be rejected");
    assert!(matches!(error, Error::InvalidClause(_)), "{error:?}");
    assert!(error.to_string().contains("at least 2 branches"), "{error}");
}

#[test]
fn age_rejects_a_hand_built_property_union_order_by() {
    let (mut arena, root) = combined(false).build();
    let target = arena.alloc(AstNode::Identifier("name".to_string()));
    let expression = arena.alloc(AstNode::PropertyAccess {
        target,
        property: "length".to_string(),
    });
    if let Ok(AstNode::UnionStatement { order_by, .. }) = arena.get_mut(root) {
        order_by.push((expression, true));
    }
    let error = compile(
        (&arena, root),
        Dialect::age("age_graph"),
        &CompileOptions::default(),
    )
    .expect_err("AGE cannot lower a property whole-union ORDER BY");
    match error {
        Error::UnsupportedFeature { dialect, feature } => {
            assert_eq!(dialect, "age");
            assert!(feature.contains("bare output-column name"), "{feature}");
        }
        other => panic!("expected UnsupportedFeature, got {other:?}"),
    }
}

#[test]
fn get_path_mode_sees_later_union_branches() {
    let mut first = branch("Person");
    let mut second = QueryBuilder::new();
    second
        .match_node(Some("p"), vec!["Employee"])
        .path_mode(PathMode::Simple)
        .field("p", "name", Some("name"));
    first.union_all(second);
    assert_eq!(
        first.get_path_mode(),
        Some(PathMode::Simple.as_str().to_string())
    );
}
