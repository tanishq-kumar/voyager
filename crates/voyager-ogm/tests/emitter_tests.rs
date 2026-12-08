use voyager_ogm::ast::*;
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::emitters::{CypherEmitter, IsoGqlEmitter, SqlPgqEmitter};
use voyager_ogm::visitor::AstVisitor;

#[test]
fn test_cypher_emitter_simple_query() {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .where_gt("p", "age", 21)
        .r#return()
        .field("p", "name", Some("actor"))
        .limit(10);

    let (arena, root) = builder.build();
    let mut emitter = CypherEmitter::new();
    let compiled = emitter
        .visit_query(&arena, root)
        .expect("Cypher emission failed");

    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) WHERE p.age > $__v0 RETURN p.name AS actor LIMIT 10"
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::Int64(21))
    );
}

#[test]
fn test_cypher_emitter_multi_hop_traversal() {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .to(vec!["ACTED_IN"], Some("r"))
        .hops(1, 2)
        .node(Some("m"), vec!["Movie"])
        .from(vec!["DIRECTED"], Some("d_rel"))
        .node(Some("d"), vec!["Director"])
        .where_contains("p", "name", "Keanu")
        .r#return()
        .field("p", "name", Some("actor"))
        .field("m", "title", Some("movie"))
        .field("d", "name", Some("director"))
        .order_by_asc("p", "name")
        .limit(5);

    let (arena, root) = builder.build();
    let mut emitter = CypherEmitter::new();
    let compiled = emitter
        .visit_query(&arena, root)
        .expect("Cypher emission failed");

    assert_eq!(
        compiled.statement,
        "MATCH (p:Person)-[r:ACTED_IN*1..2]->(m:Movie)<-[d_rel:DIRECTED]-(d:Director) WHERE p.name CONTAINS $__v0 RETURN p.name AS actor, m.title AS movie, d.name AS director ORDER BY p.name ASC LIMIT 5"
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("Keanu".into()))
    );
}

#[test]
fn test_sql_pgq_emitter_graph_table() {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .to(vec!["ACTED_IN"], Some("r"))
        .node(Some("m"), vec!["Movie"])
        .where_gt("p", "age", 25)
        .r#return()
        .field("p", "name", Some("actor"))
        .field("m", "title", Some("movie"))
        .order_by_asc("p", "name")
        .limit(10);

    let (arena, root) = builder.build();
    let mut emitter = SqlPgqEmitter::new("movies_graph");
    let compiled = emitter
        .visit_query(&arena, root)
        .expect("SQL:PGQ emission failed");

    assert_eq!(
        compiled.statement,
        "SELECT * FROM GRAPH_TABLE (movies_graph MATCH (\"p\" IS \"Person\") -[\"r\" IS \"ACTED_IN\"]-> (\"m\" IS \"Movie\") WHERE \"p\".\"age\" > $__v0 COLUMNS (\"p\".\"name\" AS \"actor\", \"m\".\"title\" AS \"movie\")) ORDER BY \"actor\" ASC NULLS LAST LIMIT 10"
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::Int64(25))
    );
}

#[test]
fn test_sql_pgq_emitter_like_translation() {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .where_contains("p", "name", "Matrix")
        .r#return()
        .field("p", "name", Some("name"));

    let (arena, root) = builder.build();
    let mut emitter = SqlPgqEmitter::new("social_network");
    let compiled = emitter
        .visit_query(&arena, root)
        .expect("SQL:PGQ emission failed");

    assert_eq!(
        compiled.statement,
        "SELECT * FROM GRAPH_TABLE (social_network MATCH (\"p\" IS \"Person\") WHERE strpos(\"p\".\"name\", $__v0) > 0 COLUMNS (\"p\".\"name\" AS \"name\"))"
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("Matrix".into()))
    );
}

#[test]
fn test_iso_gql_emitter_standard() {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("p"), vec!["Person", "Actor"])
        .to(vec!["ACTED_IN"], Some("r"))
        .node(Some("m"), vec!["Movie"])
        .where_eq("m", "released", 1999)
        .r#return()
        .field("p", "name", Some("actor"))
        .field("m", "title", Some("movie"))
        .order_by_desc("m", "released")
        .limit(15);

    let (arena, root) = builder.build();
    let mut emitter = IsoGqlEmitter::new();
    let compiled = emitter
        .visit_query(&arena, root)
        .expect("ISO GQL emission failed");

    assert_eq!(
        compiled.statement,
        "MATCH (p:Person&Actor)-[r:ACTED_IN]->(m:Movie) WHERE m.released = $__v0 RETURN p.name AS actor, m.title AS movie ORDER BY m.released DESC LIMIT 15"
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::Int64(1999))
    );
}

#[test]
fn test_cypher_emitter_procedure_call() {
    let mut arena = QueryAstArena::new();
    let arg = arena.alloc(AstNode::Literal(LiteralValue::String("Person".into())));

    let proc_handle = arena.alloc(AstNode::ProcedureCall {
        execution_mode: ExecutionMode::Normal,
        namespace: Some("apoc.path".into()),
        procedure: "subgraphNodes".into(),
        arguments: vec![arg],
        yield_items: vec!["node".into()],
    });

    let mut emitter = CypherEmitter::new();
    let compiled = emitter
        .visit_query(&arena, proc_handle)
        .expect("Procedure call emission failed");

    assert_eq!(
        compiled.statement,
        "CALL apoc.path.subgraphNodes($__v0) YIELD node"
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::String("Person".into()))
    );
}

#[test]
fn test_cypher_emitter_with_clause() {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .where_gt("p", "age", 21);
    let age_ident = builder.ident("age");
    let threshold = builder.literal(50);
    let age_filter = builder.binary_expr(age_ident, BinaryOp::Lt, threshold);
    let actor = builder.ident("actor");
    builder
        .r#with()
        .field("p", "name", Some("actor"))
        .field("p", "age", Some("age"))
        .where_expr(age_filter)
        .r#return()
        .select_expr(actor, None::<&str>)
        .limit(10);

    let (arena, root) = builder.build();
    let mut emitter = CypherEmitter::new();
    let compiled = emitter
        .visit_query(&arena, root)
        .expect("Cypher emission failed");

    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) WHERE p.age > $__v0 WITH p.name AS actor, p.age AS age WHERE age < $__v1 RETURN actor LIMIT 10"
    );
    assert_eq!(
        compiled.parameters.get("__v0"),
        Some(&LiteralValue::Int64(21))
    );
    assert_eq!(
        compiled.parameters.get("__v1"),
        Some(&LiteralValue::Int64(50))
    );
}

#[test]
fn test_with_projection_needs_alias_unless_bare_variable() {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .r#with()
        .field("p", "name", None::<&str>);
    match builder.try_build() {
        Err(voyager_ogm::Error::InvalidClause(message)) => {
            assert!(
                message.contains("WITH projection `p.name` needs an alias"),
                "{message}"
            );
            assert!(
                message.contains("only a bare variable may be projected without one"),
                "{message}"
            );
        }
        Err(other) => panic!("expected InvalidClause, got {other:?}"),
        Ok(_) => panic!("expected InvalidClause, got a built query"),
    }

    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let bare = builder.ident("p");
    builder.r#with().select_expr(bare, None::<&str>);
    assert!(builder.try_build().is_ok());

    // `field(var, "")` projects the bare variable and needs no alias.
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .r#with()
        .field("p", "", None::<&str>)
        .r#return()
        .field("p", "name", None::<&str>);
    let (arena, root) = builder
        .try_build()
        .expect("a bare variable projected with field(var, \"\") needs no alias");
    let compiled = CypherEmitter::new()
        .visit_query(&arena, root)
        .expect("Cypher emission failed");
    assert_eq!(compiled.statement, "MATCH (p:Person) WITH p RETURN p.name");
}

#[test]
fn test_sql_pgq_emitter_rejects_with_clause() {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .r#with()
        .field("p", "name", Some("name"))
        .r#return()
        .field("p", "name", Some("name"));

    let (arena, root) = builder.build();
    let mut emitter = SqlPgqEmitter::new("social_graph");
    let result = emitter.visit_query(&arena, root);

    assert!(result.is_err());
    match result.unwrap_err() {
        voyager_ogm::Error::UnsupportedFeature { dialect, feature } => {
            assert_eq!(dialect, "sql_pgq");
            assert!(feature.contains("WITH clauses"));
        }
        other => panic!("Expected UnsupportedFeature error, got {other:?}"),
    }
}

#[test]
fn test_sql_pgq_emitter_rejects_linear_clauses() {
    let mut builder = QueryBuilder::new();
    let lit_expr = builder.literal(42i64);
    builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .let_("x", lit_expr)
        .r#return()
        .field("p", "name", None::<&str>);

    let (arena, root) = builder.build();
    let mut emitter = SqlPgqEmitter::new("social_graph");
    let result = emitter.visit_query(&arena, root);

    assert!(result.is_err());
    match result.unwrap_err() {
        voyager_ogm::Error::UnsupportedFeature { dialect, feature } => {
            assert_eq!(dialect, "sql_pgq");
            assert!(feature.contains("Linear statements (LET, FILTER)"));
        }
        other => panic!("Expected UnsupportedFeature error, got {other:?}"),
    }
}

#[test]
fn test_sql_pgq_emitter_rejects_path_variable_and_mode() {
    let mut b1 = QueryBuilder::new();
    b1.r#match()
        .path_variable("p_var")
        .node(Some("p"), vec!["Person"])
        .r#return()
        .field("p", "name", None::<&str>);
    let (arena1, root1) = b1.build();
    let mut emitter1 = SqlPgqEmitter::new("social_graph");
    let res1 = emitter1.visit_query(&arena1, root1);
    assert!(res1.is_err());
    match res1.unwrap_err() {
        voyager_ogm::Error::UnsupportedFeature { dialect, feature } => {
            assert_eq!(dialect, "sql_pgq");
            assert!(feature.contains("Path variable assignment"));
        }
        other => panic!("Expected UnsupportedFeature error, got {other:?}"),
    }

    let mut b2 = QueryBuilder::new();
    b2.r#match()
        .trail()
        .node(Some("p"), vec!["Person"])
        .r#return()
        .field("p", "name", None::<&str>);
    let (arena2, root2) = b2.build();
    let mut emitter2 = SqlPgqEmitter::new("social_graph");
    let res2 = emitter2.visit_query(&arena2, root2);
    assert!(res2.is_err());
    match res2.unwrap_err() {
        voyager_ogm::Error::UnsupportedFeature { dialect, feature } => {
            assert_eq!(dialect, "sql_pgq");
            assert!(feature.contains("Path search mode"));
        }
        other => panic!("Expected UnsupportedFeature error, got {other:?}"),
    }
}

#[test]
fn test_cypher_emitter_with_where_order_by_skip_limit() {
    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let age_ident = builder.ident("age");
    let threshold = builder.literal(18);
    let age_filter = builder.binary_expr(age_ident, BinaryOp::Gt, threshold);
    let order_age = builder.ident("age");
    let return_name = builder.ident("name");
    builder
        .r#with()
        .field("p", "name", Some("name"))
        .field("p", "age", Some("age"))
        .where_expr(age_filter)
        .order_by(order_age, true)
        .skip(2)
        .limit(10)
        .r#return()
        .select_expr(return_name, None::<&str>);

    let (arena, root) = builder.build();
    let mut emitter = CypherEmitter::new();
    let compiled = emitter
        .visit_query(&arena, root)
        .expect("Cypher emission failed");

    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) WITH p.name AS name, p.age AS age WHERE age > $__v0 WITH name, age ORDER BY age ASC SKIP 2 LIMIT 10 RETURN name"
    );
}

#[test]
fn test_iso_gql_emitter_with_where_order_by_offset_limit() {
    let mut builder = QueryBuilder::new();
    builder.r#match().node(Some("p"), vec!["Person"]);
    let age_ident = builder.ident("age");
    let threshold = builder.literal(18);
    let age_filter = builder.binary_expr(age_ident, BinaryOp::Gt, threshold);
    let order_age = builder.ident("age");
    let return_name = builder.ident("name");
    builder
        .r#with()
        .field("p", "name", Some("name"))
        .field("p", "age", Some("age"))
        .where_expr(age_filter)
        .order_by(order_age, true)
        .skip(5)
        .limit(10)
        .r#return()
        .select_expr(return_name, None::<&str>);

    let (arena, root) = builder.build();
    let mut emitter = IsoGqlEmitter::new();
    let compiled = emitter
        .visit_query(&arena, root)
        .expect("ISO GQL emission failed");

    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) WITH p.name AS name, p.age AS age WHERE age > $__v0 WITH name, age ORDER BY age ASC OFFSET 5 LIMIT 10 RETURN name"
    );
}

#[test]
fn test_pagination_parameters_emit_as_parameters() {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .r#return()
        .field("p", "name", None::<&str>)
        .skip_param("s")
        .limit_param("l");
    let (arena, root) = builder.build();

    let mut cypher = CypherEmitter::new();
    assert_eq!(
        cypher.visit_query(&arena, root).unwrap().statement,
        "MATCH (p:Person) RETURN p.name SKIP $s LIMIT $l"
    );

    let mut iso = IsoGqlEmitter::new();
    assert_eq!(
        iso.visit_query(&arena, root).unwrap().statement,
        "MATCH (p:Person) RETURN p.name OFFSET $s LIMIT $l"
    );

    let mut pgq = SqlPgqEmitter::new("graph");
    assert_eq!(
        pgq.visit_query(&arena, root).unwrap().statement,
        "SELECT * FROM GRAPH_TABLE (graph MATCH (\"p\" IS \"Person\") COLUMNS (\"p\".\"name\")) LIMIT $l OFFSET $s"
    );
}

#[test]
fn test_empty_with_is_safely_ignored() {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .r#with()
        .r#return()
        .field("p", "name", None::<&str>);

    let (arena, root) = builder.build();
    let mut emitter = CypherEmitter::new();
    let compiled = emitter
        .visit_query(&arena, root)
        .expect("Cypher emission failed");

    assert_eq!(compiled.statement, "MATCH (p:Person) RETURN p.name");
}

#[test]
fn test_clauses_follow_call_order_across_with() {
    // MATCH ... WITH ... MATCH keeps the interleaved pipeline order instead of
    // rejecting the second MATCH or hoisting it before the WITH.
    let mut b = QueryBuilder::new();
    b.r#match()
        .node(Some("p1"), vec!["Person"])
        .where_eq("p1", "name", "Alice")
        .r#with()
        .field("p1", "", None::<&str>)
        .r#match()
        .node_var("p1")
        .to(vec!["KNOWS"], Some("k"))
        .node(Some("p2"), vec!["Person"])
        .r#return()
        .field("p1", "name", Some("a"))
        .field("p2", "name", Some("b"));
    let (arena, root) = b.try_build().expect("MATCH ... WITH ... MATCH pipeline");
    let compiled = CypherEmitter::new().visit_query(&arena, root).unwrap();
    assert_eq!(
        compiled.statement,
        "MATCH (p1:Person) WHERE p1.name = $__v0 WITH p1 MATCH (p1)-[k:KNOWS]->(p2:Person) RETURN p1.name AS a, p2.name AS b"
    );

    // UNWIND after WITH keeps its position too.
    let mut b = QueryBuilder::new();
    b.r#match().node(Some("p"), vec!["Person"]);
    let one = b.literal(1i64);
    let list = b.list_literal(vec![one]);
    b.r#with()
        .field("p", "", None::<&str>)
        .unwind(list, "item")
        .r#return()
        .field("p", "name", None::<&str>)
        .field("item", "", None::<&str>);
    let (arena, root) = b.try_build().expect("WITH ... UNWIND pipeline");
    let compiled = CypherEmitter::new().visit_query(&arena, root).unwrap();
    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) WITH p UNWIND [$__v0] AS item RETURN p.name, item"
    );

    // A mutation between two WITH clauses stays between them.
    let mut b = QueryBuilder::new();
    b.r#match()
        .node(Some("p"), vec!["Person"])
        .r#with()
        .field("p", "", None::<&str>)
        .set_property("p", "name", "Bob")
        .r#with()
        .field("p", "", None::<&str>)
        .r#return()
        .field("p", "name", None::<&str>);
    let (arena, root) = b.try_build().expect("WITH ... SET ... WITH pipeline");
    let compiled = CypherEmitter::new().visit_query(&arena, root).unwrap();
    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) WITH p SET p.name = $__v0 WITH p RETURN p.name"
    );
}

#[test]
fn test_clause_after_return_is_still_rejected() {
    let mut b = QueryBuilder::new();
    b.r#match()
        .node(Some("p"), vec!["Person"])
        .r#return()
        .field("p", "name", None::<&str>)
        .r#match()
        .node(Some("q"), vec!["Person"]);
    let msg = b.try_build().unwrap_err().to_string();
    assert!(msg.contains("MATCH after RETURN is not supported"), "{msg}");
    assert!(msg.contains("RETURN must be the final clause"), "{msg}");

    let mut b = QueryBuilder::new();
    b.r#match()
        .node(Some("p"), vec!["Person"])
        .r#return()
        .field("p", "name", None::<&str>)
        .set_property("p", "age", 30i64);
    let msg = b.try_build().unwrap_err().to_string();
    assert!(msg.contains("SET after RETURN is not supported"), "{msg}");

    let mut b = QueryBuilder::new();
    b.r#match()
        .node(Some("p"), vec!["Person"])
        .r#return()
        .field("p", "name", None::<&str>)
        .node(Some("q"), vec!["Person"]);
    let msg = b.try_build().unwrap_err().to_string();
    assert!(msg.contains("MATCH after RETURN is not supported"), "{msg}");

    let mut b = QueryBuilder::new();
    b.r#match()
        .node(Some("p"), vec!["Person"])
        .r#return()
        .field("p", "name", None::<&str>)
        .to(vec!["KNOWS"], None::<String>);
    let msg = b.try_build().unwrap_err().to_string();
    assert!(
        msg.contains("relationship traversal after RETURN is not supported"),
        "{msg}"
    );

    let mut b = QueryBuilder::new();
    b.r#match()
        .node(Some("p"), vec!["Person"])
        .r#return()
        .field("p", "name", None::<&str>)
        .where_gt("p", "age", 20i64);
    let msg = b.try_build().unwrap_err().to_string();
    assert!(msg.contains("WHERE after RETURN is not supported"), "{msg}");
}

#[test]
fn test_with_where_and_order_by_are_split_for_every_cypher_family_dialect() {
    let build = || {
        let mut b = QueryBuilder::new();
        b.r#match()
            .node(Some("p"), vec!["Person"])
            .r#with()
            .field("p", "", None::<&str>)
            .where_gt("p", "age", 5)
            .order_by_asc("p", "age")
            .limit(2)
            .r#return()
            .field("p", "name", None::<&str>);
        b.try_build().unwrap()
    };

    let (arena, root) = build();
    let expected = "MATCH (p:Person) WITH p WHERE p.age > $__v0 WITH p ORDER BY p.age ASC LIMIT 2 RETURN p.name";
    assert_eq!(
        CypherEmitter::new()
            .visit_query(&arena, root)
            .unwrap()
            .statement,
        expected
    );
    assert_eq!(
        CypherEmitter::new()
            .for_cypher_25()
            .visit_query(&arena, root)
            .unwrap()
            .statement,
        expected
    );
    assert_eq!(
        CypherEmitter::new()
            .for_falkordb()
            .visit_query(&arena, root)
            .unwrap()
            .statement,
        expected
    );
    assert_eq!(
        IsoGqlEmitter::new()
            .visit_query(&arena, root)
            .unwrap()
            .statement,
        expected
    );
    let age = voyager_ogm::emitters::age::AgeEmitter::new("graph")
        .visit_query(&arena, root)
        .unwrap()
        .statement;
    assert!(
        age.contains("WITH p WHERE p.age > $__v0 WITH p ORDER BY p.age ASC LIMIT 2"),
        "{age}"
    );

    // A WITH with only ordering keeps its single-clause shape.
    let mut plain = QueryBuilder::new();
    plain
        .r#match()
        .node(Some("p"), vec!["Person"])
        .r#with()
        .field("p", "", None::<&str>)
        .order_by_asc("p", "age")
        .limit(2)
        .r#return()
        .field("p", "name", None::<&str>);
    let (plain_arena, plain_root) = plain.try_build().unwrap();
    assert_eq!(
        CypherEmitter::new()
            .visit_query(&plain_arena, plain_root)
            .unwrap()
            .statement,
        "MATCH (p:Person) WITH p ORDER BY p.age ASC LIMIT 2 RETURN p.name"
    );
}

#[test]
fn test_multi_stage_pipeline_emission_and_pgq_rejection() {
    let build = || {
        let mut b = QueryBuilder::new();
        b.r#match()
            .node(Some("p"), vec!["Person"])
            .r#with()
            .field("p", "", None::<&str>)
            .r#match()
            .node_var("p")
            .to(vec!["KNOWS"], Some("k"))
            .node(Some("q"), vec!["Person"])
            .r#return()
            .field("p", "name", Some("a"))
            .field("q", "name", Some("b"));
        b.try_build().unwrap()
    };

    let (arena, root) = build();
    let expected = "WITH p MATCH (p)-[k:KNOWS]->(q:Person)";
    let cypher = CypherEmitter::new()
        .visit_query(&arena, root)
        .unwrap()
        .statement;
    assert!(cypher.contains(expected), "{cypher}");
    let cypher_25 = CypherEmitter::new()
        .for_cypher_25()
        .visit_query(&arena, root)
        .unwrap()
        .statement;
    assert!(cypher_25.contains(expected), "{cypher_25}");
    let falkordb = CypherEmitter::new()
        .for_falkordb()
        .visit_query(&arena, root)
        .unwrap()
        .statement;
    assert!(falkordb.contains(expected), "{falkordb}");
    let iso_gql = IsoGqlEmitter::new()
        .visit_query(&arena, root)
        .unwrap()
        .statement;
    assert!(iso_gql.contains(expected), "{iso_gql}");
    let age = voyager_ogm::emitters::age::AgeEmitter::new("graph")
        .visit_query(&arena, root)
        .unwrap()
        .statement;
    assert!(age.contains(expected), "{age}");

    for mut emitter in [
        SqlPgqEmitter::new("graph"),
        SqlPgqEmitter::new("graph").for_duckpgq(),
    ] {
        match emitter.visit_query(&arena, root) {
            Err(voyager_ogm::Error::UnsupportedFeature { feature, .. }) => {
                assert!(feature.contains("WITH"), "{feature}");
            }
            other => panic!("expected UNSUPPORTED_FEATURE, got {other:?}"),
        }
    }
}

#[test]
fn test_valid_with_and_mutation_after_with_still_build() {
    // Mutation after WITH is in emission order and remains valid.
    let mut b = QueryBuilder::new();
    b.r#match()
        .node(Some("p"), vec!["Person"])
        .r#with()
        .field("p", "", None::<&str>)
        .set_property("p", "age", 30i64)
        .r#return()
        .field("p", "name", None::<&str>);
    let (arena, root) = b.try_build().expect("valid WITH + SET + RETURN");
    let compiled = CypherEmitter::new().visit_query(&arena, root).unwrap();
    assert_eq!(
        compiled.statement,
        "MATCH (p:Person) WITH p SET p.age = $__v0 RETURN p.name"
    );

    // Chained WITH clauses remain valid.
    let mut b2 = QueryBuilder::new();
    b2.r#match()
        .node(Some("p"), vec!["Person"])
        .r#with()
        .field("p", "name", Some("n"))
        .r#with()
        .field("n", "", None::<&str>)
        .r#return()
        .field("n", "", None::<&str>);
    let (arena2, root2) = b2.try_build().expect("chained WITH clauses");
    let compiled2 = CypherEmitter::new().visit_query(&arena2, root2).unwrap();
    assert_eq!(
        compiled2.statement,
        "MATCH (p:Person) WITH p.name AS n WITH n RETURN n"
    );
}

#[test]
fn test_with_where_on_a_dropped_name_filters_before_projecting_on_every_dialect() {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .r#with()
        .field("p", "name", Some("n"))
        .where_gt("p", "age", 20)
        .r#return()
        .field("n", "", None::<&str>);
    let (arena, root) = builder.try_build().expect("valid WITH WHERE");

    let expected = "MATCH (p:Person) WITH p WHERE p.age > $__v0 WITH p.name AS n RETURN n";
    assert_eq!(
        CypherEmitter::new()
            .visit_query(&arena, root)
            .unwrap()
            .statement,
        expected
    );
    assert_eq!(
        CypherEmitter::new()
            .for_cypher_25()
            .visit_query(&arena, root)
            .unwrap()
            .statement,
        expected
    );
    assert_eq!(
        CypherEmitter::new()
            .for_falkordb()
            .visit_query(&arena, root)
            .unwrap()
            .statement,
        expected
    );
    assert_eq!(
        IsoGqlEmitter::new()
            .visit_query(&arena, root)
            .unwrap()
            .statement,
        expected
    );
    let age = voyager_ogm::emitters::age::AgeEmitter::new("graph")
        .visit_query(&arena, root)
        .unwrap()
        .statement;
    assert!(age.contains(expected), "{age}");
}

#[test]
fn test_with_where_order_limit_carries_and_drops_a_non_projected_order_name() {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .r#with()
        .field("p", "name", Some("n"))
        .where_gt("p", "age", 5)
        .order_by_asc("p", "age")
        .limit(2)
        .r#return()
        .field("n", "", None::<&str>);
    let (arena, root) = builder.try_build().expect("valid WITH WHERE ORDER BY");

    let expected = "MATCH (p:Person) WITH p WHERE p.age > $__v0 WITH p.name AS n, p ORDER BY p.age ASC LIMIT 2 WITH n RETURN n";
    assert_eq!(
        CypherEmitter::new()
            .visit_query(&arena, root)
            .unwrap()
            .statement,
        expected
    );
    assert_eq!(
        IsoGqlEmitter::new()
            .visit_query(&arena, root)
            .unwrap()
            .statement,
        expected
    );
    let age = voyager_ogm::emitters::age::AgeEmitter::new("graph")
        .visit_query(&arena, root)
        .unwrap()
        .statement;
    assert!(age.contains(expected), "{age}");
}

#[test]
fn test_read_after_write_inserts_an_explicit_with_on_every_dialect() {
    let mut set_builder = QueryBuilder::new();
    set_builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .set_property("p", "age", 1i64)
        .r#match()
        .node(Some("q"), vec!["Person"])
        .r#return()
        .field("q", "name", None::<&str>);
    let (set_arena, set_root) = set_builder.try_build().expect("valid SET then MATCH");

    let mut create_builder = QueryBuilder::new();
    create_builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .create()
        .node(Some("q"), vec!["Person"])
        .unwind_param("items", "item")
        .r#return()
        .field("q", "name", None::<&str>)
        .field("item", "", None::<&str>);
    let (create_arena, create_root) = create_builder
        .try_build()
        .expect("valid CREATE then UNWIND");

    for mut cypher in [CypherEmitter::new(), CypherEmitter::new().for_cypher_25()] {
        let set_statement = cypher.visit_query(&set_arena, set_root).unwrap().statement;
        assert!(
            set_statement.contains("SET p.age = $__v0 WITH p MATCH (q:Person)"),
            "{set_statement}"
        );
        let create_statement = cypher
            .visit_query(&create_arena, create_root)
            .unwrap()
            .statement;
        assert!(
            create_statement.contains("CREATE (q:Person) WITH p, q UNWIND $items AS item"),
            "{create_statement}"
        );
    }

    let falkordb_set = CypherEmitter::new()
        .for_falkordb()
        .visit_query(&set_arena, set_root)
        .unwrap()
        .statement;
    assert!(
        falkordb_set.contains("SET p.age = $__v0 WITH p MATCH (q:Person)"),
        "{falkordb_set}"
    );

    let iso_set = IsoGqlEmitter::new()
        .visit_query(&set_arena, set_root)
        .unwrap()
        .statement;
    assert!(
        iso_set.contains("SET p.age = $__v0 WITH p MATCH (q:Person)"),
        "{iso_set}"
    );
    let iso_create = IsoGqlEmitter::new()
        .visit_query(&create_arena, create_root)
        .unwrap()
        .statement;
    assert!(
        iso_create.contains("INSERT (q:Person) WITH p, q UNWIND $items AS item"),
        "{iso_create}"
    );

    let age_set = voyager_ogm::emitters::age::AgeEmitter::new("graph")
        .visit_query(&set_arena, set_root)
        .unwrap()
        .statement;
    assert!(
        age_set.contains("SET p.age = $__v0 WITH p MATCH (q:Person)"),
        "{age_set}"
    );
    let age_create = voyager_ogm::emitters::age::AgeEmitter::new("graph")
        .visit_query(&create_arena, create_root)
        .unwrap()
        .statement;
    assert!(
        age_create.contains("CREATE (q:Person) WITH p, q UNWIND $items AS item"),
        "{age_create}"
    );
}

#[test]
fn test_filter_after_with_combines_and_filter_after_mutation_adds_with() {
    let mut with_builder = QueryBuilder::new();
    with_builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .r#with()
        .field("p", "", None::<&str>)
        .where_gt("p", "age", 1);
    let filter_predicate = {
        let left = with_builder.prop("p", "age");
        let right = with_builder.literal(5i64);
        with_builder.binary_expr(left, BinaryOp::Lt, right)
    };
    with_builder
        .filter_(filter_predicate)
        .r#return()
        .field("p", "name", None::<&str>);
    let (with_arena, with_root) = with_builder.try_build().expect("valid WITH then FILTER");
    assert_eq!(
        CypherEmitter::new()
            .visit_query(&with_arena, with_root)
            .unwrap()
            .statement,
        "MATCH (p:Person) WITH p WHERE (p.age > $__v0) AND (p.age < $__v1) RETURN p.name"
    );

    let mut mutation_builder = QueryBuilder::new();
    mutation_builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .set_property("p", "age", 1i64);
    let filter_predicate = {
        let left = mutation_builder.prop("p", "age");
        let right = mutation_builder.literal(5i64);
        mutation_builder.binary_expr(left, BinaryOp::Lt, right)
    };
    mutation_builder
        .filter_(filter_predicate)
        .r#return()
        .field("p", "name", None::<&str>);
    let (mutation_arena, mutation_root) =
        mutation_builder.try_build().expect("valid SET then FILTER");
    assert_eq!(
        CypherEmitter::new()
            .visit_query(&mutation_arena, mutation_root)
            .unwrap()
            .statement,
        "MATCH (p:Person) SET p.age = $__v0 WITH p WHERE p.age < $__v1 RETURN p.name"
    );
}

#[test]
fn test_age_reserved_alias_is_quoted_in_every_with_clause() {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .r#with()
        .field("p", "name", Some("match"));
    let alias_ident = builder.ident("match");
    let literal = builder.literal("x");
    let predicate = builder.binary_expr(alias_ident, BinaryOp::Neq, literal);
    builder.where_expr(predicate);
    let order = builder.ident("match");
    builder
        .order_by(order, true)
        .limit(1)
        .r#return()
        .field("match", "", None::<&str>);
    let (arena, root) = builder.try_build().expect("valid AGE reserved alias");
    let statement = voyager_ogm::emitters::age::AgeEmitter::new("graph")
        .visit_query(&arena, root)
        .unwrap()
        .statement;
    assert!(
        statement.contains("AS `match` WHERE `match`"),
        "{statement}"
    );
    assert!(
        statement.contains("WITH `match` ORDER BY `match` ASC LIMIT 1"),
        "{statement}"
    );
    assert!(!statement.contains("WITH match"), "{statement}");
}
