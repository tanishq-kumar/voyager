#![cfg(feature = "serde")]
use std::mem::size_of;
use voyager_ogm::Error;
use voyager_ogm::ast::*;
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::governance::{GovernanceTarget, classify_statement};

#[derive(Debug, Clone, PartialEq, Eq)]
struct TestMutationInfo {
    contains_mutation: bool,
    contains_destructive_mutation: bool,
    mutation_clause: Option<&'static str>,
    destructive_clause: Option<&'static str>,
    recognized: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GovernanceSyntax {
    Sql,
    Cypher,
    Unknown,
}

fn classify_statement_mutations(stmt: &str) -> TestMutationInfo {
    classify_statement_governance(stmt)
}

fn classify_statement_governance(stmt: &str) -> TestMutationInfo {
    classify_statement_governance_for_syntax(stmt, GovernanceSyntax::Unknown)
}

fn classify_statement_governance_for_syntax(
    stmt: &str,
    syntax: GovernanceSyntax,
) -> TestMutationInfo {
    let target = match syntax {
        GovernanceSyntax::Sql => GovernanceTarget::PostgresPgq {
            standard_conforming_strings: true,
        },
        GovernanceSyntax::Cypher => GovernanceTarget::CypherNeo4j,
        GovernanceSyntax::Unknown => GovernanceTarget::Unknown,
    };
    let verdict = classify_statement(stmt, target);
    TestMutationInfo {
        contains_mutation: verdict.contains_mutation,
        contains_destructive_mutation: verdict.contains_destructive,
        mutation_clause: verdict.mutation_clause,
        destructive_clause: verdict.destructive_clause,
        recognized: verdict.recognized,
    }
}

#[test]
fn test_node_handle_memory_size() {
    // Verify that NodeHandle is strictly 4 bytes (32-bit u32)
    assert_eq!(size_of::<NodeHandle>(), 4);
    assert_eq!(size_of::<Option<NodeHandle>>(), 8); // or 4 with niche if optimized
}

#[test]
fn test_arena_basic_allocation_and_retrieval() {
    let mut arena = QueryAstArena::new();
    assert!(arena.is_empty());
    assert_eq!(arena.len(), 0);

    let lit_handle = arena.alloc(AstNode::Literal(LiteralValue::Int64(42)));
    assert_eq!(lit_handle.index(), 0);
    assert_eq!(arena.len(), 1);
    assert!(!arena.is_empty());

    let node = arena.get(lit_handle).expect("Node should exist");
    match node {
        AstNode::Literal(LiteralValue::Int64(val)) => assert_eq!(*val, 42),
        _ => panic!("Expected Literal Int64"),
    }
}

#[test]
fn test_arena_invalid_handle_error() {
    let arena = QueryAstArena::new();
    let invalid_handle = NodeHandle(999);
    let result = arena.get(invalid_handle);

    assert!(result.is_err());
    match result.unwrap_err() {
        Error::InvalidNodeHandle(idx) => assert_eq!(idx, 999),
        other => panic!("Unexpected error type: {other:?}"),
    }
}

#[test]
fn test_arena_mutable_update() {
    let mut arena = QueryAstArena::new();
    let handle = arena.alloc(AstNode::Literal(LiteralValue::String("initial".into())));

    if let AstNode::Literal(LiteralValue::String(s)) = arena.get_mut(handle).unwrap() {
        *s = "updated".into();
    }

    match arena.get(handle).unwrap() {
        AstNode::Literal(LiteralValue::String(s)) => assert_eq!(s, "updated"),
        _ => panic!("Expected updated string literal"),
    }
}

#[test]
fn test_arena_clear_and_reuse() {
    let mut arena = QueryAstArena::with_capacity(64);
    arena.alloc(AstNode::Literal(LiteralValue::Bool(true)));
    arena.alloc(AstNode::Literal(LiteralValue::Bool(false)));
    assert_eq!(arena.len(), 2);

    arena.clear();
    assert_eq!(arena.len(), 0);
    assert!(arena.is_empty());

    let new_handle = arena.alloc(AstNode::Literal(LiteralValue::Int64(100)));
    assert_eq!(new_handle.index(), 0);
}

#[test]
fn test_fluent_query_builder_simple_match() {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p"), vec!["Person"])
        .where_property("p", "age", BinaryOp::Gt, 21)
        .select_property("p", "name", Some("person_name"))
        .select_property("p", "age", Some("person_age"))
        .order_by_property("p", "age", true)
        .limit(10)
        .skip(5);

    let (arena, root) = builder.build();
    assert!(!arena.is_empty());

    let root_node = arena.get(root).expect("Root statement must exist");
    if let AstNode::QueryStatement { .. } = root_node {
        let matches = root_node.query_matches().collect::<Vec<_>>();
        assert_eq!(matches.len(), 1);
        let ret_handle = root_node
            .query_return_clause()
            .expect("Return clause should exist");
        let ret_node = arena.get(ret_handle).unwrap();

        if let AstNode::ReturnClause {
            distinct,
            projections,
            order_by,
            skip,
            limit,
        } = ret_node
        {
            assert!(!distinct);
            assert_eq!(projections.len(), 2);
            assert_eq!(order_by.len(), 1);
            assert_eq!(*limit, Some(PaginationValue::Count(10)));
            assert_eq!(*skip, Some(PaginationValue::Count(5)));
        } else {
            panic!("Expected ReturnClause");
        }
    } else {
        panic!("Expected QueryStatement");
    }
}

#[test]
fn test_fluent_query_builder_multi_hop_traversal() {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("a"), vec!["User"])
        .where_property("a", "name", BinaryOp::Eq, "Alice")
        .to_edge(
            Direction::Outgoing,
            vec!["KNOWS"],
            Some("r"),
            Some("b"),
            vec!["User"],
        )
        .hops(1, 3)
        .distinct(true)
        .select_property("a", "name", Some("user_name"))
        .select_property("b", "name", Some("friend_name"))
        .select_property_aggregate("b", "id", AggregationFunc::Count, Some("friend_count"));

    let (arena, root) = builder.build();
    assert!(arena.len() >= 6);

    let root_node = arena.get(root).unwrap();
    if let AstNode::QueryStatement { .. } = root_node {
        let matches = root_node.query_matches().collect::<Vec<_>>();
        assert_eq!(matches.len(), 1);
        let match_node = arena.get(matches[0]).unwrap();
        if let AstNode::MatchClause { paths, .. } = match_node {
            assert_eq!(paths.len(), 1);
            let path_chain = arena.get(paths[0]).unwrap();
            if let AstNode::PathChain { edges, .. } = path_chain {
                assert_eq!(edges.len(), 1);
                let edge = arena.get(edges[0]).unwrap();
                if let AstNode::EdgePattern {
                    min_hops,
                    max_hops,
                    direction,
                    ..
                } = edge
                {
                    assert_eq!(*direction, Direction::Outgoing);
                    assert_eq!(*min_hops, Some(1));
                    assert_eq!(*max_hops, Some(3));
                } else {
                    panic!("Expected EdgePattern");
                }
            } else {
                panic!("Expected PathChain");
            }
        }
    }
}

#[test]
fn test_procedure_call_ast_node() {
    let mut arena = QueryAstArena::new();
    let arg1 = arena.alloc(AstNode::Literal(LiteralValue::String("param1".into())));

    let proc_handle = arena.alloc(AstNode::ProcedureCall {
        execution_mode: ExecutionMode::Normal,
        namespace: Some("apoc.path".into()),
        procedure: "subgraphNodes".into(),
        arguments: vec![arg1],
        yield_items: vec!["node".into()],
    });

    let node = arena.get(proc_handle).unwrap();
    if let AstNode::ProcedureCall {
        namespace,
        procedure,
        arguments,
        yield_items,
        ..
    } = node
    {
        assert_eq!(namespace.as_deref(), Some("apoc.path"));
        assert_eq!(procedure, "subgraphNodes");
        assert_eq!(arguments.len(), 1);
        assert_eq!(yield_items, &["node"]);
    } else {
        panic!("Expected ProcedureCall");
    }
}

#[test]
fn test_intuitive_builder_aliases() {
    let mut builder = QueryBuilder::new();
    builder
        .node(Some("p"), vec!["Person"])
        .where_gt("p", "age", 18)
        .where_contains("p", "name", "Smith")
        .out_edge(vec!["ACTED_IN"], Some("r"))
        .node(Some("m"), vec!["Movie"])
        .hops(1, 2)
        .field("p", "name", Some("actor_name"))
        .field("m", "title", Some("movie_title"))
        .order_by_desc("m", "released")
        .limit(25)
        .skip(10);

    let (arena, root) = builder.build();
    assert!(!arena.is_empty());

    let root_node = arena.get(root).unwrap();
    if let AstNode::QueryStatement { .. } = root_node {
        let matches = root_node.query_matches().collect::<Vec<_>>();
        assert_eq!(matches.len(), 1);
        let ret = arena.get(root_node.query_return_clause().unwrap()).unwrap();
        if let AstNode::ReturnClause {
            projections,
            limit,
            skip,
            order_by,
            ..
        } = ret
        {
            assert_eq!(projections.len(), 2);
            assert_eq!(*limit, Some(PaginationValue::Count(25)));
            assert_eq!(*skip, Some(PaginationValue::Count(10)));
            assert_eq!(order_by.len(), 1);
            assert!(!order_by[0].1); // descending = false
        }
    }
}

#[test]
fn test_memgraph_gqlalchemy_chaining_style() {
    let mut builder = QueryBuilder::new();
    builder
        .r#match()
        .node(Some("p"), vec!["Person"])
        .to(vec!["ACTED_IN"], Some("r"))
        .hops(1, 2)
        .node(Some("m"), vec!["Movie"])
        .from(vec!["DIRECTED"], Some("d_rel"))
        .node(Some("d"), vec!["Director"])
        .where_gt("p", "age", 21)
        .where_eq("m", "released", 1999)
        .r#return()
        .field("p", "name", Some("actor"))
        .field("m", "title", Some("movie"))
        .field("d", "name", Some("director"))
        .order_by_asc("p", "name")
        .limit(10);

    let (arena, root) = builder.build();
    let root_node = arena.get(root).unwrap();
    if let AstNode::QueryStatement { .. } = root_node {
        let matches = root_node.query_matches().collect::<Vec<_>>();
        assert_eq!(matches.len(), 1);
        let match_node = arena.get(matches[0]).unwrap();
        if let AstNode::MatchClause {
            paths,
            where_clause,
            ..
        } = match_node
        {
            assert_eq!(paths.len(), 1);
            assert!(where_clause.is_some());

            let path = arena.get(paths[0]).unwrap();
            if let AstNode::PathChain {
                start_node, edges, ..
            } = path
            {
                let start = arena.get(*start_node).unwrap();
                if let AstNode::NodePattern {
                    variable,
                    label_expression,
                    ..
                } = start
                {
                    assert_eq!(variable.as_deref(), Some("p"));
                    assert_eq!(start.node_labels(), vec!["Person".to_string()]);
                    assert_eq!(
                        label_expression.as_ref(),
                        Some(&LabelExpression::Label("Person".into()))
                    );
                }

                assert_eq!(edges.len(), 2);

                // Edge 1: (p)-[r:ACTED_IN*1..2]->(m:Movie)
                let edge1 = arena.get(edges[0]).unwrap();
                if let AstNode::EdgePattern {
                    direction,
                    label_expression,
                    min_hops,
                    max_hops,
                    target_node,
                    ..
                } = edge1
                {
                    assert_eq!(*direction, Direction::Outgoing);
                    assert_eq!(edge1.edge_types(), vec!["ACTED_IN".to_string()]);
                    assert_eq!(
                        label_expression.as_ref(),
                        Some(&LabelExpression::Label("ACTED_IN".into()))
                    );
                    assert_eq!(*min_hops, Some(1));
                    assert_eq!(*max_hops, Some(2));
                    let target1 = arena.get(*target_node).unwrap();
                    if let AstNode::NodePattern {
                        variable,
                        label_expression,
                        ..
                    } = target1
                    {
                        assert_eq!(variable.as_deref(), Some("m"));
                        assert_eq!(target1.node_labels(), vec!["Movie".to_string()]);
                        assert_eq!(
                            label_expression.as_ref(),
                            Some(&LabelExpression::Label("Movie".into()))
                        );
                    }
                }

                // Edge 2: <-[d_rel:DIRECTED]-(d:Director)
                let edge2 = arena.get(edges[1]).unwrap();
                if let AstNode::EdgePattern {
                    direction,
                    label_expression,
                    target_node,
                    ..
                } = edge2
                {
                    assert_eq!(*direction, Direction::Incoming);
                    assert_eq!(edge2.edge_types(), vec!["DIRECTED".to_string()]);
                    assert_eq!(
                        label_expression.as_ref(),
                        Some(&LabelExpression::Label("DIRECTED".into()))
                    );
                    let target2 = arena.get(*target_node).unwrap();
                    if let AstNode::NodePattern {
                        variable,
                        label_expression,
                        ..
                    } = target2
                    {
                        assert_eq!(variable.as_deref(), Some("d"));
                        assert_eq!(target2.node_labels(), vec!["Director".to_string()]);
                        assert_eq!(
                            label_expression.as_ref(),
                            Some(&LabelExpression::Label("Director".into()))
                        );
                    }
                }
            }
        }

        let ret = arena.get(root_node.query_return_clause().unwrap()).unwrap();
        if let AstNode::ReturnClause {
            projections, limit, ..
        } = ret
        {
            assert_eq!(projections.len(), 3);
            assert_eq!(*limit, Some(PaginationValue::Count(10)));
        }
    }
}

#[test]
fn test_query_builder_has_mutations() {
    // Pure read query
    let mut read_b = QueryBuilder::new();
    read_b
        .match_node(Some("p"), vec!["Person"])
        .where_eq("p", "age", 30)
        .select_property("p", "name", None::<String>);
    assert!(!read_b.has_mutations());

    // Create clause
    let mut create_b = QueryBuilder::new();
    create_b.create().node(Some("n"), vec!["Node"]);
    assert!(create_b.has_mutations());

    // Merge clause
    let mut merge_b = QueryBuilder::new();
    merge_b.merge().node(Some("n"), vec!["Node"]);
    assert!(merge_b.has_mutations());

    // Set clause
    let mut set_b = QueryBuilder::new();
    set_b
        .r#match()
        .node(Some("n"), vec!["Node"])
        .set_property("n", "active", true);
    assert!(set_b.has_mutations());

    // Delete clause
    let mut del_b = QueryBuilder::new();
    del_b
        .r#match()
        .node(Some("n"), vec!["Node"])
        .delete(vec!["n"]);
    assert!(del_b.has_mutations());

    // Detach delete clause
    let mut detach_b = QueryBuilder::new();
    detach_b
        .r#match()
        .node(Some("n"), vec!["Node"])
        .detach_delete(vec!["n"]);
    assert!(detach_b.has_mutations());

    // Remove property clause
    let mut rem_b = QueryBuilder::new();
    rem_b
        .r#match()
        .node(Some("n"), vec!["Node"])
        .remove_property("n", "score");
    assert!(rem_b.has_mutations());
}

#[test]
fn test_query_builder_import_match_patterns_deduplication() {
    use std::collections::HashSet;

    let mut p1 = QueryBuilder::new();
    p1.r#match()
        .node(Some("p"), vec!["Person"])
        .to(vec!["WORKS_AT"], None::<String>)
        .node(Some("c"), vec!["Company"]);

    let mut p2 = QueryBuilder::new();
    p2.r#match()
        .node(Some("p"), vec!["Person"])
        .to(vec!["MANAGES"], None::<String>)
        .node(Some("c"), vec!["Company"]);

    let mut main_b = QueryBuilder::new();
    let mut seen_vars = HashSet::new();

    main_b.import_match_patterns(&mut p1, &mut seen_vars);
    assert!(seen_vars.contains("p"));
    assert!(seen_vars.contains("c"));

    main_b.import_match_patterns(&mut p2, &mut seen_vars);

    let (arena, root) = main_b.build();
    let root_node = arena.get(root).unwrap();
    if let AstNode::QueryStatement { .. } = root_node {
        let matches = root_node.query_matches().collect::<Vec<_>>();
        assert_eq!(matches.len(), 1);
        let match_node = arena.get(matches[0]).unwrap();
        if let AstNode::MatchClause { paths, .. } = match_node {
            assert_eq!(paths.len(), 2);

            // Path 1 should have labels
            if let AstNode::PathChain {
                start_node, edges, ..
            } = arena.get(paths[0]).unwrap()
            {
                let start = arena.get(*start_node).unwrap();
                if let AstNode::NodePattern { variable, .. } = start {
                    assert_eq!(variable.as_deref(), Some("p"));
                    assert_eq!(start.node_labels(), vec!["Person".to_string()]);
                }
                let edge = arena.get(edges[0]).unwrap();
                if let AstNode::EdgePattern { target_node, .. } = edge {
                    let target = arena.get(*target_node).unwrap();
                    if let AstNode::NodePattern { variable, .. } = target {
                        assert_eq!(variable.as_deref(), Some("c"));
                        assert_eq!(target.node_labels(), vec!["Company".to_string()]);
                    }
                }
            }

            // Path 2 should have NO labels because p and c were in seen_vars
            if let AstNode::PathChain {
                start_node, edges, ..
            } = arena.get(paths[1]).unwrap()
            {
                let start = arena.get(*start_node).unwrap();
                if let AstNode::NodePattern {
                    variable,
                    label_expression,
                    ..
                } = start
                {
                    assert_eq!(variable.as_deref(), Some("p"));
                    assert!(
                        label_expression.is_none(),
                        "Expected empty label_expression for reused variable p, got {label_expression:?}"
                    );
                    assert!(
                        start.node_labels().is_empty(),
                        "Expected empty labels for reused variable p"
                    );
                }
                let edge = arena.get(edges[0]).unwrap();
                if let AstNode::EdgePattern { target_node, .. } = edge {
                    let target = arena.get(*target_node).unwrap();
                    if let AstNode::NodePattern {
                        variable,
                        label_expression,
                        ..
                    } = target
                    {
                        assert_eq!(variable.as_deref(), Some("c"));
                        assert!(
                            label_expression.is_none(),
                            "Expected empty label_expression for reused variable c, got {label_expression:?}"
                        );
                        assert!(
                            target.node_labels().is_empty(),
                            "Expected empty labels for reused variable c"
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn test_label_expression_parsing_and_combinators() {
    // 1. Single label
    let expr = LabelExpression::parse("Person").unwrap();
    assert_eq!(expr, LabelExpression::Label("Person".into()));
    assert_eq!(expr.collect_labels(), vec!["Person".to_string()]);
    assert!(expr.is_simple_conjunction());
    assert_eq!(expr.to_conjunction_labels(), Some(vec!["Person".into()]));

    // 2. Wildcard
    assert_eq!(
        LabelExpression::parse("%").unwrap(),
        LabelExpression::Wildcard
    );
    assert_eq!(
        LabelExpression::parse("*").unwrap(),
        LabelExpression::Wildcard
    );

    // 3. Negation
    let not_expr = LabelExpression::parse("!Bot").unwrap();
    assert_eq!(
        not_expr,
        LabelExpression::Not(Box::new(LabelExpression::Label("Bot".into())))
    );
    assert_eq!(not_expr.collect_labels(), vec!["Bot".to_string()]);
    assert!(!not_expr.is_simple_conjunction());

    // 4. Conjunction
    let and_expr = LabelExpression::parse("Person & Developer").unwrap();
    assert_eq!(
        and_expr,
        LabelExpression::And(
            Box::new(LabelExpression::Label("Person".into())),
            Box::new(LabelExpression::Label("Developer".into()))
        )
    );
    assert_eq!(
        and_expr.to_conjunction_labels(),
        Some(vec!["Person".into(), "Developer".into()])
    );

    // 5. Disjunction
    let or_expr = LabelExpression::parse("Teacher | Student").unwrap();
    assert_eq!(
        or_expr,
        LabelExpression::Or(
            Box::new(LabelExpression::Label("Teacher".into())),
            Box::new(LabelExpression::Label("Student".into()))
        )
    );
    assert_eq!(
        or_expr.to_disjunction_labels(),
        Some(vec!["Teacher".into(), "Student".into()])
    );

    // 6. Deeply nested: (A & (B | !C))
    let nested = LabelExpression::parse("(A & (B | !C))").unwrap();
    let expected = LabelExpression::and(
        LabelExpression::label("A"),
        LabelExpression::or(
            LabelExpression::label("B"),
            LabelExpression::not(LabelExpression::label("C")),
        ),
    );
    assert_eq!(nested, expected);
    assert_eq!(nested.collect_labels(), vec!["A", "B", "C"]);

    // 7. Heuristic parsing & helpers
    let from_labels = LabelExpression::from_labels(["Person", "Developer"]).unwrap();
    assert_eq!(from_labels, and_expr);

    let from_edges = LabelExpression::from_edge_types(["Teacher", "Student"]).unwrap();
    assert_eq!(from_edges, or_expr);
}

#[test]
fn test_label_expression_ast_dialects_emission() {
    use voyager_ogm::emitters::{CypherEmitter, IsoGqlEmitter, SqlPgqEmitter};
    use voyager_ogm::visitor::AstVisitor;

    // Test 1: Complex nested node expression: (Person | "Company") & !Inactive
    let complex_expr = LabelExpression::parse("(Person | Company) & !Inactive").unwrap();
    let mut b = QueryBuilder::new();
    let n_id = b.ident("n");
    b.r#match()
        .node_expr(Some("n"), complex_expr)
        .r#return()
        .select_expr(n_id, None::<String>);

    let (arena, root) = b.build();

    let mut cypher = CypherEmitter::new();
    assert_eq!(
        cypher.visit_query(&arena, root).unwrap().statement,
        "MATCH (n:(Person|Company)&!Inactive) RETURN n"
    );

    let mut gql = IsoGqlEmitter::new();
    assert_eq!(
        gql.visit_query(&arena, root).unwrap().statement,
        "MATCH (n:(Person|Company)&!Inactive) RETURN n"
    );

    let mut pgq = SqlPgqEmitter::new("voyager_graph");
    let pgq_err = pgq.visit_query(&arena, root).unwrap_err();
    match pgq_err {
        voyager_ogm::Error::UnsupportedFeature { dialect, feature } => {
            assert_eq!(dialect, "sql_pgq");
            assert!(
                feature.contains("Label expression with negation/conjunction/grouping")
                    || feature.contains("Whole entity column projection")
            );
        }
        other => panic!("Expected UnsupportedFeature, got {other:?}"),
    }

    // When returning a property column, node label expression with negation/conjunction/grouping is rejected:
    let mut b1_prop = QueryBuilder::new();
    let expr1_prop = LabelExpression::parse("(Person | Company) & !Inactive").unwrap();
    b1_prop
        .r#match()
        .node_expr(Some("n"), expr1_prop)
        .r#return()
        .field("n", "name", None::<String>);
    let (arena1_prop, root1_prop) = b1_prop.build();
    let pgq1_prop_err = pgq.visit_query(&arena1_prop, root1_prop).unwrap_err();
    match pgq1_prop_err {
        voyager_ogm::Error::UnsupportedFeature { dialect, feature } => {
            assert_eq!(dialect, "sql_pgq");
            assert!(feature.contains("Label expression with negation/conjunction/grouping"));
        }
        other => panic!("Expected UnsupportedFeature, got {other:?}"),
    }

    // Node label disjunction compiles successfully:
    let mut b1_disj = QueryBuilder::new();
    let expr1_disj = LabelExpression::parse("Person | Company").unwrap();
    b1_disj
        .r#match()
        .node_expr(Some("n"), expr1_disj)
        .r#return()
        .field("n", "name", None::<String>);
    let (arena1_disj, root1_disj) = b1_disj.build();
    let pgq1_disj_compiled = pgq.visit_query(&arena1_disj, root1_disj).unwrap();
    assert_eq!(
        pgq1_disj_compiled.statement,
        "SELECT * FROM GRAPH_TABLE (voyager_graph MATCH (\"n\" IS \"Person\" | \"Company\") COLUMNS (\"n\".\"name\"))"
    );

    // Test 2: Edge traversal with disjunction: -[r:KNOWS|FOLLOWS]->
    let mut b2 = QueryBuilder::new();
    let a_id = b2.ident("a");
    b2.r#match()
        .node(Some("a"), vec!["User"])
        .to(vec!["KNOWS", "FOLLOWS"], Some("r"))
        .node(Some("b"), vec!["User"])
        .r#return()
        .select_expr(a_id, None::<String>);

    let (arena2, root2) = b2.build();

    let mut cypher2 = CypherEmitter::new();
    assert_eq!(
        cypher2.visit_query(&arena2, root2).unwrap().statement,
        "MATCH (a:User)-[r:KNOWS|FOLLOWS]->(b:User) RETURN a"
    );

    let mut gql2 = IsoGqlEmitter::new();
    assert_eq!(
        gql2.visit_query(&arena2, root2).unwrap().statement,
        "MATCH (a:User)-[r:KNOWS|FOLLOWS]->(b:User) RETURN a"
    );

    let mut pgq2 = SqlPgqEmitter::new("voyager_graph");
    let pgq2_err = pgq2.visit_query(&arena2, root2).unwrap_err();
    match pgq2_err {
        voyager_ogm::Error::UnsupportedFeature { dialect, feature } => {
            assert_eq!(dialect, "sql_pgq");
            assert!(feature.contains("Whole entity column projection"));
        }
        other => panic!("Expected UnsupportedFeature, got {other:?}"),
    }

    // Test 3: Edge traversal with disjunction and valid property column:
    let mut b3 = QueryBuilder::new();
    b3.r#match()
        .node(Some("a"), vec!["User"])
        .to(vec!["KNOWS", "FOLLOWS"], Some("r"))
        .node(Some("b"), vec!["User"])
        .r#return()
        .field("a", "id", None::<String>);

    let (arena3, root3) = b3.build();
    let mut pgq3 = SqlPgqEmitter::new("voyager_graph");
    assert_eq!(
        pgq3.visit_query(&arena3, root3).unwrap().statement,
        "SELECT * FROM GRAPH_TABLE (voyager_graph MATCH (\"a\" IS \"User\") -[\"r\" IS \"KNOWS\" | \"FOLLOWS\"]-> (\"b\" IS \"User\") COLUMNS (\"a\".\"id\"))"
    );

    // Test 4: Edge traversal with negation rejected for SQL:PGQ:
    let mut b4 = QueryBuilder::new();
    let expr4 = LabelExpression::parse("!KNOWS").unwrap();
    b4.r#match()
        .node(Some("a"), vec!["User"])
        .to_expr(expr4, Some("r"))
        .node(Some("b"), vec!["User"])
        .r#return()
        .field("a", "id", None::<String>);
    let (arena4, root4) = b4.build();
    let mut pgq4 = SqlPgqEmitter::new("voyager_graph");
    let pgq4_err = pgq4.visit_query(&arena4, root4).unwrap_err();
    match pgq4_err {
        voyager_ogm::Error::UnsupportedFeature { dialect, feature } => {
            assert_eq!(dialect, "sql_pgq");
            assert!(
                feature.contains("Relationship type expression with negation/conjunction/grouping")
            );
        }
        other => panic!("Expected UnsupportedFeature, got {other:?}"),
    }
}

#[test]
fn test_label_expression_topology_extraction() {
    use voyager_ogm::topology::GraphTopology;

    let query = "MATCH (a:Person)-[r:KNOWS|FOLLOWS]->(b:Company) RETURN a";
    let topo = GraphTopology::from_query_str(query);

    let a_node = topo.nodes.iter().find(|n| n.id == "a").unwrap();
    assert_eq!(a_node.labels, vec!["Person"]);
    assert_eq!(
        a_node.label_expression,
        Some(LabelExpression::Label("Person".into()))
    );

    let b_node = topo.nodes.iter().find(|n| n.id == "b").unwrap();
    assert_eq!(b_node.labels, vec!["Company"]);
    assert_eq!(
        b_node.label_expression,
        Some(LabelExpression::Label("Company".into()))
    );

    let edge = &topo.edges[0];
    assert_eq!(edge.types, vec!["KNOWS", "FOLLOWS"]);
    assert_eq!(
        edge.label_expression,
        Some(LabelExpression::or(
            LabelExpression::label("KNOWS"),
            LabelExpression::label("FOLLOWS")
        ))
    );
}

#[test]
fn test_label_expression_serde_roundtrip() {
    let expr = LabelExpression::parse("(A & (B | !C))").unwrap();
    let json = serde_json::to_string(&expr).expect("Serialization failed");
    let deserialized: LabelExpression =
        serde_json::from_str(&json).expect("Deserialization failed");
    assert_eq!(expr, deserialized);
}

#[test]
fn test_ast_mutation_and_destructive_detection_per_clause() {
    use voyager_ogm::{CompileOptions, Dialect, compile};

    // 1. Read-only MATCH query
    let mut read_builder = QueryBuilder::new();
    read_builder
        .match_node(Some("p"), vec!["Person"])
        .select_property("p", "name", None::<String>);
    assert!(!read_builder.has_mutations());
    assert!(!read_builder.has_destructive_mutations());
    assert_eq!(read_builder.first_mutation_clause(), None);
    let compiled_read =
        compile(&read_builder, Dialect::Cypher, &CompileOptions::default()).unwrap();
    assert_eq!(compiled_read.contains_mutation, Some(false));
    assert_eq!(compiled_read.contains_destructive_mutation, Some(false));
    assert_eq!(compiled_read.mutation_clause, None);
    let (read_arena, _) = read_builder.build();
    assert!(!read_arena.contains_mutation());
    assert!(!read_arena.contains_destructive_mutation());

    // 2. CREATE clause (mutation, non-destructive)
    let mut create_builder = QueryBuilder::new();
    create_builder.create().node(Some("p"), vec!["Person"]);
    assert!(create_builder.has_mutations());
    assert!(!create_builder.has_destructive_mutations());
    assert_eq!(create_builder.first_mutation_clause(), Some("CREATE"));
    let compiled_create =
        compile(&create_builder, Dialect::Cypher, &CompileOptions::default()).unwrap();
    assert_eq!(compiled_create.contains_mutation, Some(true));
    assert_eq!(compiled_create.contains_destructive_mutation, Some(false));
    assert_eq!(compiled_create.mutation_clause.as_deref(), Some("CREATE"));
    let (create_arena, _) = create_builder.build();
    assert!(create_arena.contains_mutation());
    assert!(!create_arena.contains_destructive_mutation());
    assert_eq!(create_arena.first_mutation_clause(), Some("CREATE"));

    // 3. MERGE clause (mutation, non-destructive)
    let mut merge_builder = QueryBuilder::new();
    merge_builder.merge().node(Some("p"), vec!["Person"]);
    assert!(merge_builder.has_mutations());
    assert!(!merge_builder.has_destructive_mutations());
    assert_eq!(merge_builder.first_mutation_clause(), Some("MERGE"));
    let compiled_merge =
        compile(&merge_builder, Dialect::Cypher, &CompileOptions::default()).unwrap();
    assert_eq!(compiled_merge.contains_mutation, Some(true));
    assert_eq!(compiled_merge.contains_destructive_mutation, Some(false));
    assert_eq!(compiled_merge.mutation_clause.as_deref(), Some("MERGE"));
    let (merge_arena, _) = merge_builder.build();
    assert!(merge_arena.contains_mutation());
    assert!(!merge_arena.contains_destructive_mutation());

    // 4. SET clause (mutation, non-destructive)
    let mut set_builder = QueryBuilder::new();
    set_builder
        .match_node(Some("p"), vec!["Person"])
        .set_property("p", "age", 42);
    assert!(set_builder.has_mutations());
    assert!(!set_builder.has_destructive_mutations());
    assert_eq!(set_builder.first_mutation_clause(), Some("SET"));
    let compiled_set = compile(&set_builder, Dialect::Cypher, &CompileOptions::default()).unwrap();
    assert_eq!(compiled_set.contains_mutation, Some(true));
    assert_eq!(compiled_set.contains_destructive_mutation, Some(false));
    assert_eq!(compiled_set.mutation_clause.as_deref(), Some("SET"));
    let (set_arena, _) = set_builder.build();
    assert!(set_arena.contains_mutation());
    assert!(!set_arena.contains_destructive_mutation());

    // 5. DELETE clause (destructive)
    let mut delete_builder = QueryBuilder::new();
    delete_builder
        .match_node(Some("p"), vec!["Person"])
        .delete(vec!["p"]);
    assert!(delete_builder.has_mutations());
    assert!(delete_builder.has_destructive_mutations());
    assert_eq!(delete_builder.first_destructive_clause(), Some("DELETE"));
    let compiled_delete =
        compile(&delete_builder, Dialect::Cypher, &CompileOptions::default()).unwrap();
    assert_eq!(compiled_delete.contains_mutation, Some(true));
    assert_eq!(compiled_delete.contains_destructive_mutation, Some(true));
    assert_eq!(
        compiled_delete.destructive_clause.as_deref(),
        Some("DELETE")
    );
    let (delete_arena, _) = delete_builder.build();
    assert!(delete_arena.contains_mutation());
    assert!(delete_arena.contains_destructive_mutation());
    assert_eq!(delete_arena.first_destructive_clause(), Some("DELETE"));

    // 6. DETACH DELETE clause (destructive)
    let mut detach_builder = QueryBuilder::new();
    detach_builder
        .match_node(Some("p"), vec!["Person"])
        .detach_delete(vec!["p"]);
    assert!(detach_builder.has_mutations());
    assert!(detach_builder.has_destructive_mutations());
    assert_eq!(
        detach_builder.first_destructive_clause(),
        Some("DETACH DELETE")
    );
    let compiled_detach =
        compile(&detach_builder, Dialect::Cypher, &CompileOptions::default()).unwrap();
    assert_eq!(compiled_detach.contains_mutation, Some(true));
    assert_eq!(compiled_detach.contains_destructive_mutation, Some(true));
    assert_eq!(
        compiled_detach.destructive_clause.as_deref(),
        Some("DETACH DELETE")
    );
    let (detach_arena, _) = detach_builder.build();
    assert!(detach_arena.contains_mutation());
    assert!(detach_arena.contains_destructive_mutation());

    // 7. REMOVE clause (destructive)
    let mut remove_builder = QueryBuilder::new();
    remove_builder
        .match_node(Some("p"), vec!["Person"])
        .remove_property("p", "age");
    assert!(remove_builder.has_mutations());
    assert!(remove_builder.has_destructive_mutations());
    assert_eq!(remove_builder.first_destructive_clause(), Some("REMOVE"));
    let compiled_remove =
        compile(&remove_builder, Dialect::Cypher, &CompileOptions::default()).unwrap();
    assert_eq!(compiled_remove.contains_mutation, Some(true));
    assert_eq!(compiled_remove.contains_destructive_mutation, Some(true));
    assert_eq!(
        compiled_remove.destructive_clause.as_deref(),
        Some("REMOVE")
    );
    let (remove_arena, _) = remove_builder.build();
    assert!(remove_arena.contains_mutation());
    assert!(remove_arena.contains_destructive_mutation());
}

#[test]
fn test_procedure_calls_classify_known_mutations_and_destruction() {
    use voyager_ogm::{CompileOptions, Dialect, compile};

    let mut write_proc = QueryBuilder::new();
    write_proc.call_procedure("apoc.periodic.iterate", vec![]);
    assert!(write_proc.has_mutations());
    assert!(write_proc.has_destructive_mutations());
    let (write_arena, _) = write_proc.build();
    assert!(write_arena.contains_mutation());
    assert!(write_arena.contains_destructive_mutation());

    let mut create_proc = QueryBuilder::new();
    create_proc.call_procedure("apoc.create.node", vec![]);
    assert!(create_proc.has_mutations());
    assert!(!create_proc.has_destructive_mutations());

    let mut gds_write = QueryBuilder::new();
    gds_write.call_procedure("gds.pageRank.write", vec![]);
    assert!(gds_write.has_mutations());
    assert!(!gds_write.has_destructive_mutations());

    let mut drop_proc = QueryBuilder::new();
    drop_proc.call_procedure("db.index.fulltext.drop", vec![]);
    assert!(drop_proc.has_mutations());
    assert!(drop_proc.has_destructive_mutations());

    let mut read_proc = QueryBuilder::new();
    read_proc.call_procedure("apoc.path.expandConfig", vec![]);
    assert!(!read_proc.has_mutations());
    assert!(!read_proc.has_destructive_mutations());
    let compiled_read = compile(&read_proc, Dialect::Cypher, &CompileOptions::default()).unwrap();
    assert_eq!(compiled_read.contains_mutation, Some(false));

    let mut dest = QueryBuilder::new();
    dest.call_procedure("apoc.nodes.delete", vec![]);
    let compiled = compile(&dest, Dialect::Cypher, &CompileOptions::default()).unwrap();
    assert_eq!(compiled.contains_mutation, Some(true));
    assert_eq!(compiled.contains_destructive_mutation, Some(true));
}

#[test]
fn test_read_only_procedures_are_not_classified_as_mutations() {
    let read_only = [
        "gds.graph.project",
        "gds.graph.project.cypher",
        "gds.pageRank.stream",
        "gds.pageRank.stats",
        "gds.wcc.stats",
        "apoc.index.search",
        "apoc.trigger.list",
        "apoc.periodic.list",
        "apoc.meta.schema",
        "apoc.meta.stats",
        "db.labels",
        "db.schema.visualization",
        "db.schema.nodeTypeProperties",
        "dbms.components",
    ];
    for procedure in read_only {
        let mut builder = QueryBuilder::new();
        builder.call_procedure(procedure, vec![]);
        assert!(
            !builder.has_mutations(),
            "{procedure} must not count as a mutation"
        );
        assert!(
            !builder.has_destructive_mutations(),
            "{procedure} must not count as destructive"
        );
    }
}

#[test]
fn test_write_procedures_are_classified_precisely() {
    let cases = [
        ("gds.pageRank.write", true, false),
        ("gds.nodeSimilarity.mutate", true, false),
        ("gds.graph.drop", true, true),
        ("gds.graph.project", false, false),
        ("apoc.periodic.iterate", true, true),
        ("apoc.periodic.commit", true, true),
        ("apoc.periodic.submit", true, true),
        ("apoc.periodic.repeat", true, true),
        ("apoc.periodic.countdown", true, true),
        ("apoc.periodic.list", false, false),
        ("apoc.trigger.add", true, false),
        ("apoc.trigger.install", true, false),
        ("apoc.trigger.remove", true, true),
        ("apoc.trigger.drop", true, true),
        ("apoc.trigger.start", true, false),
        ("apoc.trigger.stop", true, false),
        ("apoc.index.search", false, false),
    ];
    for (procedure, mutating, destructive) in cases {
        let mut builder = QueryBuilder::new();
        builder.call_procedure(procedure, vec![]);
        assert_eq!(
            builder.has_mutations(),
            mutating,
            "unexpected mutation classification for {procedure}"
        );
        assert_eq!(
            builder.has_destructive_mutations(),
            destructive,
            "unexpected destructive classification for {procedure}"
        );
    }
}

#[test]
fn test_classify_nested_block_comment_is_unrecognized_but_keeps_flags() {
    let info = classify_statement_mutations("MATCH (n) /* /* */ DETACH DELETE n");
    assert!(!info.recognized);
    assert!(info.contains_mutation);
    assert!(info.contains_destructive_mutation);
    assert_eq!(info.mutation_clause, Some("DETACH DELETE"));
    assert_eq!(info.destructive_clause, Some("DETACH DELETE"));
}

#[test]
fn test_classify_unterminated_block_comment_is_unrecognized() {
    let info = classify_statement_mutations("MATCH (n) /* DELETE");
    assert!(!info.recognized);
    assert!(!info.contains_mutation);
    assert!(!info.contains_destructive_mutation);
    assert_eq!(info.mutation_clause, None);
    assert_eq!(info.destructive_clause, None);
}

#[test]
fn test_classify_plain_block_comment_before_read_is_recognized() {
    let info = classify_statement_mutations("/* note */ MATCH (n) RETURN n");
    assert!(info.recognized);
    assert!(!info.contains_mutation);
    assert!(!info.contains_destructive_mutation);
    assert_eq!(info.mutation_clause, None);
    assert_eq!(info.destructive_clause, None);
}

#[test]
fn test_governance_blocks_destructive_age_cypher_bodies() {
    for statement in [
        "SELECT * FROM cypher('g', $$MATCH (n) DETACH DELETE n$$) AS (a agtype)",
        "SELECT * FROM ag_catalog.cypher('g', $$MATCH (n) DETACH DELETE n$$) AS (a agtype)",
        "SELECT * FROM ag_catalog.cypher('g', $tag$MATCH (n) DETACH DELETE n$tag$) AS (a agtype)",
        "SELECT * FROM cypher('g', $$MATCH (n) DELETE n$$) AS (a agtype)",
    ] {
        let info = classify_statement_governance(statement);
        assert!(
            info.contains_destructive_mutation,
            "{statement} must be destructive"
        );
    }
}

#[test]
fn test_governance_blocks_unrecognized_age_cypher_bodies() {
    for statement in [
        "SELECT * FROM cypher('g', $$CREATE (n)$$) AS (a agtype)",
        "SELECT * FROM ag_catalog.cypher('g', $$DO what$$) AS (a agtype)",
        "SELECT * FROM cypher('g', $$MATCH (n) $$ || $$CREATE (m)$$) AS (a agtype)",
        "SELECT * FROM cypher('g', $$MATCH (n) RETURN n UNION CALL apoc.schema.assert({},{})$$) AS (a agtype)",
    ] {
        let info = classify_statement_governance(statement);
        assert!(
            !info.recognized,
            "{statement} must not be recognized as a read"
        );
    }
}

#[test]
fn test_governance_allows_read_age_cypher_body() {
    for statement in [
        "SELECT * FROM cypher('g', $$MATCH (n) RETURN n$$) AS (a agtype)",
        "SELECT * FROM ag_catalog.cypher('g', $tag$MATCH (n) RETURN n$tag$) AS (a agtype)",
        "SELECT * FROM cypher('g', $$MATCH (n) RETURN n$$) AS (a agtype), cypher('g', $$MATCH (m) RETURN m$$) AS (b agtype)",
    ] {
        let info = classify_statement_governance(statement);
        assert!(info.recognized, "{statement} must stay recognized");
        assert!(
            !info.contains_destructive_mutation,
            "{statement} must not be destructive"
        );
    }
}

#[test]
fn test_governance_blocks_a_destructive_generic_dollar_body() {
    for statement in [
        "SELECT $$DROP TABLE zz_fix540_dollar$$",
        "SELECT $tag$MATCH (n) DETACH DELETE n$tag$",
        "SELECT $$DELETE FROM zz_fix540_dollar$$",
        "SELECT $$TRUNCATE zz_fix540_dollar$$",
        "SELECT $$MATCH (n) REMOVE n.x$$",
    ] {
        let info = classify_statement_governance(statement);
        assert!(
            info.contains_destructive_mutation,
            "{statement} must be destructive"
        );
    }
}

#[test]
fn test_governance_blocks_wide_dbms_calls() {
    for statement in [
        "CALL dbms.killTransaction(\"x\")",
        "CALL dbms.killQuery(\"x\")",
        "CALL db.createLabel('ZzFix540')",
        "CALL db.index.fulltext.createNodeIndex('i', ['L'], ['p'])",
    ] {
        let info = classify_statement_governance(statement);
        assert!(!info.recognized, "{statement} must not be recognized");
    }
}

#[test]
fn test_governance_checks_every_call_not_only_the_leading_one() {
    for statement in [
        "RETURN 1 UNION CALL apoc.schema.assert({},{}) YIELD label RETURN label",
        "RETURN 1 UNION CALL apoc.schema.assert YIELD label RETURN label",
        "MATCH (n) CALL apoc.schema.assert({},{})",
        "MATCH (n) CALL dbms.killTransaction('x')",
        "WITH 1 AS x CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'DELETE n', {})",
        "RETURN 1 UNION CALL db.index.fulltext.createNodeIndex('i', ['L'], ['p'])",
        "MATCH (n) RETURN n UNION CALL apoc.index.search('i', 'x')",
    ] {
        let info = classify_statement_governance(statement);
        assert!(!info.recognized, "{statement} must not be recognized");
    }
}

#[test]
fn test_governance_allows_listed_read_procedures() {
    for statement in [
        "CALL db.labels()",
        "CALL db.labels() YIELD label RETURN label UNION CALL db.relationshipTypes() YIELD relationshipType RETURN relationshipType",
        "CALL db.relationshipTypes()",
        "CALL db.propertyKeys()",
        "CALL db.indexes()",
        "CALL db.indexDetails('i')",
        "CALL db.constraints()",
        "CALL db.info()",
        "CALL db.ping()",
        "CALL db.awaitIndex('i')",
        "CALL db.awaitIndexes()",
        "CALL db.stats.retrieve('GRAPH COUNTS')",
        "CALL db.schema.visualization()",
        "CALL db.schema.nodeTypeProperties()",
        "CALL db.schema.relTypeProperties()",
        "CALL dbms.components()",
        "CALL dbms.procedures()",
        "CALL dbms.functions()",
        "CALL dbms.listConfig()",
        "CALL dbms.showCurrentUser()",
        "CALL dbms.listQueries()",
        "CALL dbms.listTransactions()",
        "CALL dbms.listConnections()",
        "CALL dbms.cluster.overview()",
        "CALL dbms.routing.getRoutingTable({}, 'neo4j')",
        "CALL mg.procedures()",
        "CALL mg.functions()",
        "CALL schema.node_type_properties()",
        "CALL schema.rel_type_properties()",
        "CALL apoc.meta.graph()",
        "CALL apoc.help('match')",
        "CALL apoc.version()",
        "CALL apoc.coll.flatten([[1], [2]])",
        "CALL apoc.text.capitalize('hello')",
        "CALL apoc.convert.toJson({a: 1})",
        "CALL apoc.date.format(0)",
        "CALL apoc.map.fromPairs([['a', 1]])",
        "CALL apoc.number.format(1)",
        "CALL apoc.path.expand(n, 'KNOWS>', '', 1, 2)",
        "CALL apoc.algo.dijkstra(n, m, 'KNOWS', 'w')",
    ] {
        let info = classify_statement_governance_for_syntax(statement, GovernanceSyntax::Cypher);
        assert!(info.recognized, "{statement} must be recognized as a read");
        assert!(
            !info.contains_destructive_mutation,
            "{statement} must not be destructive"
        );
    }
}

#[test]
fn test_governance_does_not_confuse_identifiers_named_call() {
    let info = classify_statement_governance("MATCH (n) RETURN n.call AS call");
    assert!(info.recognized);
    assert!(!info.contains_destructive_mutation);
}

#[test]
fn test_governance_sql_backslash_and_dollar_quote_rules() {
    // Remove local legacy import; top-level helper delegates to classify_statement.

    // SQL standard_conforming_strings: backslash is literal in '...' and "...", escapes only in E'...'.
    for destructive in [
        "WITH d AS (SELECT 'a\\' AS s) DELETE FROM zz_fix540_t",
        "WITH d AS (SELECT 1 AS \"a\\\") DELETE FROM zz_fix540_dq --\"",
        "WITH d AS (SELECT U&'a\\' AS s) DELETE FROM zz_fix540_u",
        "WITH d AS (SELECT 1 AS U&\"a\\\") DELETE FROM zz_fix540_udq --\"",
        "WITH x$$ AS (DELETE FROM zz_fix540_cte RETURNING *) SELECT 1",
        "SELECT x$$ ; DELETE FROM zz_fix540_t",
        "SELECT $$hello $tag$ world$$; DELETE FROM zz_fix540_t",
        "SELECT /* outer /* inner */ still comment */ 1; DELETE FROM zz_fix540_t",
        "SELECT 1 -- comment\rDELETE FROM zz_fix540_t",
        "SELECT E'a\\\\' AS s; DELETE FROM zz_fix540_t",
    ] {
        let sql_info = classify_statement_governance_for_syntax(destructive, GovernanceSyntax::Sql);
        assert!(
            sql_info.contains_destructive_mutation,
            "SQL rules must catch {destructive}: {sql_info:?}"
        );
        let unknown_info = classify_statement_governance(destructive);
        assert!(
            unknown_info.contains_destructive_mutation || !unknown_info.recognized,
            "Unknown rules must block {destructive}: {unknown_info:?}"
        );
    }

    // Unterminated E'...', nested /* /* */, or trailing unclosed $$ must fail closed under SQL rules.
    for unclassifiable in [
        "WITH d AS (SELECT E'a\\' AS s) DELETE FROM zz_fix540_t",
        "SELECT /* outer /* inner */ 1",
        "SELECT $$unterminated",
        "SELECT x$$ ; DELETE FROM zz_fix540_t $$",
    ] {
        let sql_info =
            classify_statement_governance_for_syntax(unclassifiable, GovernanceSyntax::Sql);
        assert!(
            !sql_info.recognized,
            "unterminated SQL construct must not be recognized: {unclassifiable}"
        );
    }

    // Valid SQL reads with trailing backslash in '...' / "..." stay allowed under SQL rules.
    for valid_sql in [
        "SELECT 'a\\' AS s",
        "SELECT 1 AS \"a\\\"",
        "SELECT /* outer /* inner */ */ 1",
    ] {
        let sql_info = classify_statement_governance_for_syntax(valid_sql, GovernanceSyntax::Sql);
        assert!(sql_info.recognized, "valid SQL read blocked: {valid_sql}");
        assert!(
            !sql_info.contains_destructive_mutation,
            "valid SQL read marked destructive: {valid_sql}"
        );
    }
}

#[test]
fn test_governance_cypher_undirected_pattern_and_quotes() {
    // Remove local legacy import; top-level helper delegates to classify_statement.

    // `--` is an undirected relationship in Cypher, not a line comment.
    let del = classify_statement_governance_for_syntax(
        "MATCH (a)--(b) DETACH DELETE a",
        GovernanceSyntax::Cypher,
    );
    assert!(del.contains_destructive_mutation);
    assert!(
        classify_statement_governance("MATCH (a)--(b) DETACH DELETE a")
            .contains_destructive_mutation
    );

    let read = classify_statement_governance_for_syntax(
        "MATCH (a)--(b) RETURN count(a)",
        GovernanceSyntax::Cypher,
    );
    assert!(read.recognized);
    assert!(!read.contains_destructive_mutation);

    // Escaped backslash before closing quote exposes DETACH DELETE; lone \' is unterminated.
    let escaped = classify_statement_governance_for_syntax(
        "MATCH (n) WHERE n.s = 'a\\\\' DETACH DELETE n",
        GovernanceSyntax::Cypher,
    );
    assert!(escaped.contains_destructive_mutation);

    let unterminated = classify_statement_governance_for_syntax(
        "MATCH (n) WHERE n.s = 'a\\' RETURN n",
        GovernanceSyntax::Cypher,
    );
    assert!(!unterminated.recognized);
}

#[test]
fn test_governance_set_property_erasure_and_replace_all() {
    use voyager_ogm::ast::LiteralValue;
    // Remove local legacy import; top-level helper delegates to classify_statement.
    use voyager_ogm::{CompileOptions, Dialect, QueryBuilder, compile};

    for destructive in [
        "MATCH (n) SET n.p = null",
        "MATCH (n) SET n.p = NULL RETURN n",
        "MATCH (n) SET n['p'] = null",
        "MATCH (n) SET n.a = 1, n.p = null",
        "MATCH (n) SET n += {p: null}",
        "MATCH (n) SET n += {p: null, q: 1}",
        "MATCH (n) SET n += {p: null + 0}",
        "MATCH (n) SET n += $map",
        "MATCH (n) SET n += {p: $map}",
        "MATCH (n) SET n.p = null + 0",
        "MATCH (n) SET n.p = $val",
        "MATCH (n) SET n.p = coalesce(1, null)",
        "MATCH (n) SET n.p = 1 + 2",
        "MATCH (n) SET n = {}",
        "MATCH (n) SET n = {a: 1}",
        "MATCH (n) SET n = $map",
        "MATCH (n) SET n = m",
        "CALL { WITH n SET n = {} } IN TRANSACTIONS",
        "CALL (n) { SET n.p = null }",
    ] {
        let info = classify_statement_governance_for_syntax(destructive, GovernanceSyntax::Cypher);
        assert!(
            info.contains_destructive_mutation,
            "{destructive} must be destructive: {info:?}"
        );
        assert_eq!(info.destructive_clause, Some("SET"), "{destructive}");
    }

    for allowed in [
        "MATCH (n) SET n += {a: 1} RETURN n",
        "MATCH (n) SET n += {} RETURN n",
        "MATCH (n) SET n += {a: 'text', b: [1, 2], c: {d: true}} RETURN n",
        "MATCH (n) SET n.p = 42 RETURN n",
        "MATCH (n) SET n.p = -1.5e3 RETURN n",
        "MATCH (n) SET n.p = true RETURN n",
        "MATCH (n) SET n.p = 'null' RETURN n",
        "MATCH (n) SET n.p = [1, 'two'] RETURN n",
        "MATCH (n) SET n.p = {a: 1} RETURN n",
        "MATCH (n) SET n:Active RETURN n",
    ] {
        let info = classify_statement_governance_for_syntax(allowed, GovernanceSyntax::Cypher);
        assert!(info.recognized, "{allowed} must be recognized");
        assert!(
            !info.contains_destructive_mutation,
            "{allowed} must not be destructive: {info:?}"
        );
    }

    let mut null_prop_builder = QueryBuilder::new();
    null_prop_builder
        .match_node(Some("n"), vec!["Person"])
        .set_property("n", "p", LiteralValue::Null);
    assert!(null_prop_builder.has_destructive_mutations());
    let compiled = compile(
        &null_prop_builder,
        Dialect::Cypher,
        &CompileOptions::default(),
    )
    .unwrap();
    assert_eq!(compiled.contains_destructive_mutation, Some(true));
    assert_eq!(compiled.destructive_clause.as_deref(), Some("SET"));
}

#[test]
fn test_governance_blocks_data_modifying_sql_ctes() {
    // Remove local legacy import; top-level helper delegates to classify_statement.

    for destructive in [
        "WITH u AS (UPDATE zz_fix576_t SET email = NULL WHERE id = 1 RETURNING *) SELECT count(*) FROM u",
        "WITH u AS (DELETE FROM zz_fix576_t RETURNING *) SELECT count(*) FROM u",
        "WITH u AS (INSERT INTO zz_fix576_t (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET email = NULL RETURNING *) SELECT count(*) FROM u",
        "WITH u AS (MERGE INTO zz_fix576_t USING zz_fix576_s ON zz_fix576_t.id = zz_fix576_s.id WHEN MATCHED THEN UPDATE SET email = NULL RETURNING *) SELECT count(*) FROM u",
        "WITH u AS MATERIALIZED (UPDATE zz_fix576_t SET email = NULL RETURNING *) SELECT 1",
        "WITH u AS NOT MATERIALIZED (DELETE FROM zz_fix576_t RETURNING *) SELECT 1",
        "WITH u AS (INSERT INTO zz_fix576_t (id) VALUES (1) RETURNING *) SELECT count(*) FROM u",
        "INSERT INTO zz_fix576_t (id) VALUES (1) ON CONFLICT (id) DO UPDATE SET email = NULL",
    ] {
        let info = classify_statement_governance_for_syntax(destructive, GovernanceSyntax::Sql);
        assert!(
            info.contains_destructive_mutation,
            "{destructive} must be destructive: {info:?}"
        );
    }

    for allowed in [
        "WITH u AS (SELECT 1 AS x) SELECT * FROM u",
        "INSERT INTO zz_fix576_t (id, email) VALUES (1, 'kept')",
        "INSERT INTO zz_fix576_t (id) VALUES (1) ON CONFLICT (id) DO NOTHING",
    ] {
        let info = classify_statement_governance_for_syntax(allowed, GovernanceSyntax::Sql);
        assert!(info.recognized, "{allowed} must be recognized: {info:?}");
        assert!(
            !info.contains_destructive_mutation,
            "{allowed} must not be destructive: {info:?}"
        );
    }
}

#[test]
fn test_governance_allows_new_read_forms_and_blocks_destructive_inside_each() {
    for allowed in [
        "CALL { MATCH (n) RETURN n } RETURN n",
        "CALL (n) { MATCH (n) RETURN n } RETURN n",
        "CYPHER 5 MATCH (n) RETURN n",
        "CYPHER 25 MATCH (n) RETURN n",
        "LET x = 1 RETURN x AS x",
        "FILTER true RETURN 1 AS x",
        "FOR x IN [1, 2, 3] RETURN x",
        "PROFILE RETURN 1 AS x",
        "PROFILE MATCH (n) RETURN n",
        "CYPHER 25 PROFILE MATCH (n) RETURN n",
        "CALL db.index.fulltext.queryNodes('idx', 'q') YIELD node RETURN node",
        "CALL db.index.fulltext.queryRelationships('idx', 'q') YIELD relationship RETURN relationship",
        "CALL db.index.vector.queryNodes('idx', 5, [0.1]) YIELD node RETURN node",
        "CALL db.index.vector.queryRelationships('idx', 5, [0.1]) YIELD relationship RETURN relationship",
        "CALL vector_search.search('idx', 1, [1.0]) YIELD node RETURN node",
        "CALL text_search.search('idx', 'q') YIELD node RETURN node",
        "CALL text_search.search_all('idx', 'q') YIELD node RETURN node",
        "CALL db.idx.fulltext.queryNodes('idx', 'q') YIELD node RETURN node",
        "CALL db.idx.vector.queryNodes('idx', 5, [0.1]) YIELD node RETURN node",
    ] {
        let info = classify_statement_governance_for_syntax(allowed, GovernanceSyntax::Cypher);
        assert!(info.recognized, "{allowed} must be recognized: {info:?}");
        assert!(
            !info.contains_destructive_mutation,
            "{allowed} must not be destructive: {info:?}"
        );
    }

    for blocked in [
        "CALL { MATCH (n) DETACH DELETE n } RETURN 1",
        "CALL (n) { MATCH (n) SET n = {} } RETURN 1",
        "CALL { DO $$ BEGIN END $$ }",
        "CYPHER 5 MATCH (n) DETACH DELETE n",
        "CYPHER 25 MATCH (n) SET n.p = null",
        "CYPHER 25",
        "LET x = 1 MATCH (n) DETACH DELETE n",
        "FILTER true MATCH (n) DELETE n",
        "FOR x IN [1] MATCH (n) REMOVE n.p",
        "PROFILE MATCH (n) DETACH DELETE n",
        "PROFILE DO $$ BEGIN END $$",
        "PROFILE",
        "CALL db.index.fulltext.queryNodes('idx', 'q') YIELD node DETACH DELETE node",
        "CALL db.index.vector.queryNodes('idx', 5, [0.1]) YIELD node SET node = {}",
        "CALL vector_search.search('idx', 1, [1.0]) YIELD node DELETE node",
        "CALL text_search.search_all('idx', 'q') YIELD node SET node.p = null",
        "CALL db.idx.fulltext.queryNodes('idx', 'q') YIELD node DETACH DELETE node",
        "CALL db.idx.vector.queryNodes('idx', 5, [0.1]) YIELD node DELETE node",
    ] {
        let info = classify_statement_governance(blocked);
        assert!(
            info.contains_destructive_mutation || !info.recognized,
            "{blocked} must be blocked: {info:?}"
        );
    }
}

#[test]
fn test_governance_dollar_after_digit_nbsp_and_age_body_escapes() {
    // Remove local legacy import; top-level helper delegates to classify_statement.

    // 1. PostgreSQL lexes `1$$a$$` as `1` followed by dollar-quoted string `$$a$$`.
    let digit_dollar_read =
        classify_statement_governance_for_syntax("SELECT 1$$a$$", GovernanceSyntax::Sql);
    assert!(digit_dollar_read.recognized, "{digit_dollar_read:?}");
    assert!(!digit_dollar_read.contains_destructive_mutation);

    let digit_dollar_destructive = classify_statement_governance_for_syntax(
        "SELECT 1$$DELETE FROM zz_t$$",
        GovernanceSyntax::Sql,
    );
    assert!(
        digit_dollar_destructive.contains_destructive_mutation,
        "1$$DELETE FROM zz_t$$ must catch DELETE: {digit_dollar_destructive:?}"
    );
    assert!(
        classify_statement_governance("SELECT 1$$DELETE FROM zz_t$$").contains_destructive_mutation
    );

    // 2. NBSP (U+00A0) is NOT whitespace in PostgreSQL (`SELECT\u{00A0}1` fails closed in Sql),
    // while it IS Unicode whitespace in Cypher and must not by itself make dual-dialect
    // statements (`Unknown` / `classify_statement_mutations`) unrecognized.
    let nbsp_sql =
        classify_statement_governance_for_syntax("SELECT\u{00A0}1", GovernanceSyntax::Sql);
    assert!(
        !nbsp_sql.recognized,
        "NBSP must fail closed in SQL: {nbsp_sql:?}"
    );

    let nbsp_unknown = classify_statement_governance("SELECT\u{00A0}1");
    assert!(
        nbsp_unknown.recognized && !nbsp_unknown.contains_mutation,
        "Cypher whitespace alone must not fail Unknown governance: {nbsp_unknown:?}"
    );

    let nbsp_cypher =
        classify_statement_governance_for_syntax("RETURN\u{00A0}1", GovernanceSyntax::Cypher);
    assert!(
        nbsp_cypher.recognized,
        "NBSP is Unicode whitespace in Cypher: {nbsp_cypher:?}"
    );

    // Cypher governance keeps `recognized` from the written Cypher reading even
    // when a block comment nests; only `classify_statement_mutations` forces it
    // false for the ambiguous comment boundary.
    let nested_cypher = classify_statement_governance_for_syntax(
        "MATCH (n) /* /* */ DETACH DELETE n",
        GovernanceSyntax::Cypher,
    );
    assert!(
        nested_cypher.recognized && nested_cypher.contains_destructive_mutation,
        "Cypher governance must keep the written reading: {nested_cypher:?}"
    );

    // 3. Unknown syntax fails closed on nested block comments (`/* /* */ */`) and errors.
    let unknown_nested = classify_statement_governance("RETURN 1 /* /* */ */");
    assert!(
        !unknown_nested.recognized,
        "Unknown must reject nested block comment: {unknown_nested:?}"
    );

    // 4. AGE `cypher()` bodies use CYPHER_AGE_BODY: both `''`/`""` and `\'`/`\"` work,
    // and NBSP inside the AGE body is NOT whitespace (fails closed).
    for age_ok in [
        "SELECT * FROM cypher('g', $$MATCH (n) WHERE n.s = 'a''b' RETURN n$$) AS (a agtype)",
        "SELECT * FROM cypher('g', $$MATCH (n) WHERE n.s = 'a\\'b' RETURN n$$) AS (a agtype)",
        "SELECT * FROM cypher('g', $$MATCH (n) WHERE n.s = \"a\"\"b\" RETURN n$$) AS (a agtype)",
        "SELECT * FROM cypher('g', $$MATCH (n) WHERE n.s = \"a\\\"b\" RETURN n$$) AS (a agtype)",
    ] {
        let info = classify_statement_governance_for_syntax(age_ok, GovernanceSyntax::Sql);
        assert!(
            info.recognized,
            "AGE body must be recognized: {age_ok}: {info:?}"
        );
        assert!(!info.contains_destructive_mutation);
    }

    for age_bad in [
        "SELECT * FROM cypher('g', $$MATCH (n) WHERE n.s = 'a''b' DETACH DELETE n$$) AS (a agtype)",
        "SELECT * FROM cypher('g', $$RETURN\u{00A0}1$$) AS (a agtype)",
        "SELECT * FROM cypher('g', $$MATCH (n) WHERE n.s = 'unterminated$$) AS (a agtype)",
    ] {
        let info = classify_statement_governance_for_syntax(age_bad, GovernanceSyntax::Sql);
        assert!(
            info.contains_destructive_mutation || !info.recognized,
            "AGE body must be blocked: {age_bad}: {info:?}"
        );
    }

    // 5. Quoted procedure names, BOM/NBSP-prefixed statements, and trailing-comma SET lists.
    for cypher_quoted_ok in [
        "CALL `db.labels`()",
        "CALL `db`.`labels`()",
        "CALL `mg.procedures`() YIELD name RETURN name",
    ] {
        let info =
            classify_statement_governance_for_syntax(cypher_quoted_ok, GovernanceSyntax::Cypher);
        assert!(
            info.recognized && !info.contains_mutation && !info.contains_destructive_mutation,
            "backticked read-only Cypher procedure must be allowed: {cypher_quoted_ok}: {info:?}"
        );
    }
    let cypher_quoted_destructive = classify_statement_governance_for_syntax(
        "MATCH (n) CALL `apoc.nodes.delete`(1)",
        GovernanceSyntax::Cypher,
    );
    assert!(
        !cypher_quoted_destructive.recognized
            && cypher_quoted_destructive.contains_destructive_mutation,
        "backticked destructive procedure must be blocked: {cypher_quoted_destructive:?}"
    );
    assert!(
        !classify_statement_governance_for_syntax("CALL \"db.labels\"()", GovernanceSyntax::Sql,)
            .recognized
    );
    assert!(
        !classify_statement_mutations("CALL \"db.labels\"()").recognized,
        "unified Unknown classifier does not allow double-quoted CALL procedure names"
    );
    let nbsp_cypher_read_gov =
        classify_statement_governance("MATCH\u{00A0}(n)\u{00A0}RETURN\u{00A0}n");
    assert!(
        nbsp_cypher_read_gov.recognized
            && !nbsp_cypher_read_gov.contains_mutation
            && !nbsp_cypher_read_gov.contains_destructive_mutation,
        "NBSP-separated Cypher read must stay recognized in Unknown: {nbsp_cypher_read_gov:?}"
    );
    assert!(!classify_statement_governance("\u{FEFF}SELECT 1").recognized);
    let nbsp_cypher_read_mut =
        classify_statement_mutations("MATCH\u{00A0}(n)\u{00A0}RETURN\u{00A0}n");
    assert!(
        nbsp_cypher_read_mut.recognized
            && !nbsp_cypher_read_mut.contains_mutation
            && !nbsp_cypher_read_mut.contains_destructive_mutation,
        "NBSP-separated Cypher read must stay recognized in Unknown: {nbsp_cypher_read_mut:?}"
    );
    assert!(!classify_statement_mutations("\u{FEFF}SELECT 1").recognized);
    assert!(classify_statement_mutations("SELECT\u{00A0}1").recognized);
    assert!(
        classify_statement_mutations("MATCH (n) SET n.p = [1, ]").contains_destructive_mutation
    );

    // 6. Fail-closed regression cases: leading/embedded invisible/format/space-like chars
    // glued to keywords and `1$$...$$` dollar-quote shapes must never become safer than origin/main.
    for nbsp_drop in ["\u{00A0}DROP TABLE t", "DROP\u{00A0}TABLE t"] {
        let mut_info = classify_statement_mutations(nbsp_drop);
        assert!(
            mut_info.contains_destructive_mutation && mut_info.destructive_clause == Some("DROP"),
            "classify_statement_mutations must keep {nbsp_drop:?} destructive: {mut_info:?}"
        );
        let gov_unknown = classify_statement_governance(nbsp_drop);
        assert!(
            gov_unknown.contains_destructive_mutation && !gov_unknown.recognized,
            "classify_statement_governance must block {nbsp_drop:?}: {gov_unknown:?}"
        );
        let gov_sql = classify_statement_governance_for_syntax(nbsp_drop, GovernanceSyntax::Sql);
        assert!(
            gov_sql.contains_destructive_mutation && !gov_sql.recognized,
            "Sql governance must block {nbsp_drop:?}: {gov_sql:?}"
        );
    }
    for destructive_prefix in [
        "\u{FEFF}DROP TABLE t",
        "\u{200B}DROP TABLE t",
        "\u{200C}DROP TABLE t",
        "\u{200D}DROP TABLE t",
        "\u{2060}DROP TABLE t",
        "MATCH (n) \u{FEFF}DELETE n",
        "MATCH (n) WHERE n.x = $\u{200B}DROP RETURN n",
        "CALL \u{200B}DROP()",
    ] {
        let mut_info = classify_statement_mutations(destructive_prefix);
        assert!(
            mut_info.contains_destructive_mutation && !mut_info.recognized,
            "classify_statement_mutations must flag and fail closed on {destructive_prefix:?}: {mut_info:?}"
        );
        let gov_unknown = classify_statement_governance(destructive_prefix);
        assert!(
            gov_unknown.contains_destructive_mutation && !gov_unknown.recognized,
            "classify_statement_governance must flag and fail closed on {destructive_prefix:?}: {gov_unknown:?}"
        );
        let gov_sql =
            classify_statement_governance_for_syntax(destructive_prefix, GovernanceSyntax::Sql);
        assert!(
            gov_sql.contains_destructive_mutation && !gov_sql.recognized,
            "Sql governance must flag and fail closed on {destructive_prefix:?}: {gov_sql:?}"
        );
    }

    for invisible_read in [
        "MATCH (n) RETURN n.\u{200B}x",
        "MATCH (n) RETURN n.\u{2060}x",
        "MATCH (n) WHERE n.x = $\u{200C}x RETURN n",
        "MATCH (n) SET n.\u{200B}p = 1",
        "CALL db.\u{200B}labels()",
    ] {
        assert!(
            !classify_statement_mutations(invisible_read).recognized,
            "mutations must fail closed on {invisible_read:?}"
        );
        assert!(
            !classify_statement_governance(invisible_read).recognized,
            "governance must fail closed on {invisible_read:?}"
        );
    }

    let age_invisible = classify_statement_governance_for_syntax(
        "SELECT * FROM cypher('g', $$ MATCH (n) RETURN n.\u{200B}x $$) AS (v agtype)",
        GovernanceSyntax::Sql,
    );
    assert!(!age_invisible.recognized, "{age_invisible:?}");
    let age_invisible_drop = classify_statement_governance_for_syntax(
        "SELECT * FROM cypher('g', $$ \u{2060}DROP TABLE t $$) AS (v agtype)",
        GovernanceSyntax::Sql,
    );
    assert!(
        age_invisible_drop.contains_destructive_mutation && !age_invisible_drop.recognized,
        "{age_invisible_drop:?}"
    );

    // 7. Legitimate Unicode letters/digits/marks and quoted/backticked/string forms stay recognized
    // with the same mutation verdict as origin/main.
    for unicode_read in [
        "MATCH (n:Personne) RETURN n.prénom",
        "MATCH (n:`Ünï`) RETURN n",
        "SELECT prénom FROM t",
        "MATCH (n) WHERE n.名前 = $名前 RETURN n",
        "MATCH (n:Personne) WHERE n.pre\u{0301}nom = $pre\u{0301}nom RETURN n",
        "MATCH (n:`Ünï ©`) RETURN n",
        "SELECT \"a\u{00A0}b\" FROM t",
        "SELECT 'a\u{FEFF}b' FROM t",
        "MATCH (n) WHERE n.x = $`prénom` RETURN n",
        "SELECT v$prénom FROM t",
    ] {
        let mut_info = classify_statement_mutations(unicode_read);
        assert!(
            mut_info.recognized
                && !mut_info.contains_mutation
                && !mut_info.contains_destructive_mutation,
            "classify_statement_mutations must recognize {unicode_read:?}: {mut_info:?}"
        );
        let gov_info = classify_statement_governance(unicode_read);
        assert!(
            gov_info.recognized
                && !gov_info.contains_mutation
                && !gov_info.contains_destructive_mutation,
            "classify_statement_governance must recognize {unicode_read:?}: {gov_info:?}"
        );
    }
    for dollar_sql_ok in [
        "SELECT $$a©b$$",
        "SELECT $$RETURN 1$$",
        "SELECT * FROM cypher('g', $$MATCH (n) RETURN 1$$) AS (v agtype)",
    ] {
        let dollar_verdict =
            classify_statement_governance_for_syntax(dollar_sql_ok, GovernanceSyntax::Sql);
        assert!(
            dollar_verdict.recognized
                && !dollar_verdict.contains_mutation
                && !dollar_verdict.contains_destructive_mutation,
            "SQL governance must recognize dollar-quoted read {dollar_sql_ok:?}: {dollar_verdict:?}"
        );
    }

    let unicode_create_gov = classify_statement_governance("CREATE (n:Café {nom:'é'})");
    assert!(
        !unicode_create_gov.recognized
            && unicode_create_gov.contains_mutation
            && unicode_create_gov.mutation_clause == Some("CREATE")
            && !unicode_create_gov.contains_destructive_mutation,
        "CREATE governance must block non-read mutation: {unicode_create_gov:?}"
    );
    let age_unicode = classify_statement_governance_for_syntax(
        "SELECT * FROM cypher('g', $$ MATCH (n:Personne) RETURN n.prénom $$) AS (v agtype)",
        GovernanceSyntax::Sql,
    );
    assert!(
        age_unicode.recognized && !age_unicode.contains_mutation,
        "AGE body with Unicode letters must stay recognized: {age_unicode:?}"
    );

    for glued_dollar in [
        "SELECT 1$$INSERT INTO t VALUES (1)$$",
        "SELECT 1$$CREATE (n)$$",
        "SELECT 1$$MERGE (n:Label {id: 1})$$",
    ] {
        let mut_info = classify_statement_mutations(glued_dollar);
        assert!(
            !mut_info.recognized,
            "classify_statement_mutations must fail closed on {glued_dollar:?}: {mut_info:?}"
        );
        let gov_unknown = classify_statement_governance(glued_dollar);
        assert!(
            !gov_unknown.recognized,
            "classify_statement_governance must fail closed on {glued_dollar:?}: {gov_unknown:?}"
        );
        let gov_cypher =
            classify_statement_governance_for_syntax(glued_dollar, GovernanceSyntax::Cypher);
        assert!(
            !gov_cypher.recognized,
            "Cypher governance must fail closed on {glued_dollar:?}: {gov_cypher:?}"
        );
    }

    // 8. Dialect comments (`--` in SQL, `//` in Cypher) with non-letter symbols stay
    // recognized in their own dialect, while mutation keywords that are code in the
    // other dialect still count under Unknown.
    for (comment_read, syntax) in [
        ("SELECT 1 -- \u{1F600}", GovernanceSyntax::Sql),
        ("SELECT 'x' -- \u{00A9}", GovernanceSyntax::Sql),
        ("MATCH (n) RETURN n // \u{1F600}", GovernanceSyntax::Cypher),
    ] {
        let gov_info = classify_statement_governance_for_syntax(comment_read, syntax);
        assert!(
            gov_info.recognized
                && !gov_info.contains_mutation
                && !gov_info.contains_destructive_mutation,
            "governance({syntax:?}) must recognize comment symbol in {comment_read:?}: {gov_info:?}"
        );
    }

    for (code_in_other_dialect, expected_clause) in [
        ("MATCH (n) -- DETACH DELETE n", "DETACH DELETE"),
        ("MATCH (n) -- \u{200B}DELETE n", "DELETE"),
        ("SELECT 1 // DROP TABLE t", "DROP"),
        ("SELECT 1 // \u{200B}DROP TABLE t", "DROP"),
    ] {
        let mut_info = classify_statement_mutations(code_in_other_dialect);
        assert!(
            mut_info.contains_destructive_mutation
                && mut_info.destructive_clause == Some(expected_clause),
            "mutations must catch code in other dialect {code_in_other_dialect:?}: {mut_info:?}"
        );
        let gov_info = classify_statement_governance(code_in_other_dialect);
        assert!(
            gov_info.contains_destructive_mutation
                && gov_info.destructive_clause == Some(expected_clause),
            "governance(Unknown) must catch code in other dialect {code_in_other_dialect:?}: {gov_info:?}"
        );
    }

    // An unterminated string inside the other dialect's comment still fails closed.
    assert!(!classify_statement_mutations("SELECT 1 -- 'unterminated").recognized);
    assert!(!classify_statement_governance("SELECT 1 -- 'unterminated").recognized);

    // 9. XID_Continue identifier classification: middle dot (U+00B7, Other_ID_Continue) is
    // accepted, while non-XID_Continue symbols (emoji, ©, superscript ²) fail closed.
    let xid_middot = classify_statement_mutations("SELECT a\u{00B7}b FROM t");
    assert!(xid_middot.recognized && !xid_middot.contains_mutation);
    for non_xid_read in [
        "MATCH (n:\u{1F600}) RETURN n",
        "MATCH (n:\u{00B2}) RETURN n",
        "SELECT a\u{00A9}b FROM t",
    ] {
        assert!(
            !classify_statement_mutations(non_xid_read).recognized,
            "non-XID_Continue must fail closed: {non_xid_read:?}"
        );
        assert!(
            !classify_statement_governance(non_xid_read).recognized,
            "governance must fail closed: {non_xid_read:?}"
        );
    }

    // 10. Default_Ignorable_Code_Point characters accepted by XID_Continue (e.g. U+034F, U+115F,
    // U+17B4, U+180B, U+180F, U+3164, U+FE00, U+FE0F, U+FFA0, U+E0100) must fail closed and
    // flag glued keywords across mutations and all governance syntaxes.
    for ignorable_destructive in [
        "MATCH (n) DETACH\u{034F}DELETE n",
        "DROP\u{034F} TABLE t",
        "DELETE\u{034F} FROM t",
        "TRUNCATE\u{180B} t",
        "DO $$\u{034F}DROP TABLE t$$",
        "WITH x AS (SELECT 1) DELETE\u{034F} FROM t",
        "MATCH (n) DETACH\u{FE0F}DELETE n",
        "MATCH (n) DETACH\u{180B}DELETE n",
        "MATCH (n) DETACH\u{180F}DELETE n",
        "MATCH (n) DETACH\u{E0100}DELETE n",
        "MATCH (n) DETACH\u{FE00}DELETE n",
        "MATCH (n) DETACH\u{17B4}DELETE n",
        "MATCH (n) DETACH\u{115F}DELETE n",
        "MATCH (n) DETACH\u{3164}DELETE n",
        "MATCH (n) DETACH\u{FFA0}DELETE n",
        "MATCH (n) REMOVE\u{034F} n.p",
    ] {
        let mut_info = classify_statement_mutations(ignorable_destructive);
        assert!(
            mut_info.contains_destructive_mutation && !mut_info.recognized,
            "mutations must block and fail closed on {ignorable_destructive:?}: {mut_info:?}"
        );
        let gov_unknown = classify_statement_governance(ignorable_destructive);
        assert!(
            gov_unknown.contains_destructive_mutation && !gov_unknown.recognized,
            "governance(Unknown) must block and fail closed on {ignorable_destructive:?}: {gov_unknown:?}"
        );
        let gov_sql =
            classify_statement_governance_for_syntax(ignorable_destructive, GovernanceSyntax::Sql);
        assert!(
            gov_sql.contains_destructive_mutation && !gov_sql.recognized,
            "governance(Sql) must block and fail closed on {ignorable_destructive:?}: {gov_sql:?}"
        );
        let gov_cypher = classify_statement_governance_for_syntax(
            ignorable_destructive,
            GovernanceSyntax::Cypher,
        );
        assert!(
            gov_cypher.contains_destructive_mutation && !gov_cypher.recognized,
            "governance(Cypher) must block and fail closed on {ignorable_destructive:?}: {gov_cypher:?}"
        );
    }

    let age_ignorable =
        "SELECT * FROM cypher('g', $$ MATCH (n) DETACH\u{034F}DELETE n $$) AS (v agtype)";
    let age_mut = classify_statement_mutations(age_ignorable);
    assert!(
        age_mut.contains_destructive_mutation,
        "mutations must flag AGE Default_Ignorable glue: {age_mut:?}"
    );
    let age_gov_unknown = classify_statement_governance(age_ignorable);
    assert!(
        age_gov_unknown.contains_destructive_mutation && !age_gov_unknown.recognized,
        "governance(Unknown) must block AGE Default_Ignorable glue: {age_gov_unknown:?}"
    );
    let age_gov_sql =
        classify_statement_governance_for_syntax(age_ignorable, GovernanceSyntax::Sql);
    assert!(
        age_gov_sql.contains_destructive_mutation && !age_gov_sql.recognized,
        "governance(Sql) must block AGE Default_Ignorable glue: {age_gov_sql:?}"
    );

    for ignorable_read in [
        "SELECT a\u{034F}b FROM t",
        "SELECT a\u{FE0F}b FROM t",
        "SELECT a\u{180B}b FROM t",
        "SELECT a\u{180F}b FROM t",
        "SELECT a\u{E0100}b FROM t",
        "SELECT a\u{17B4}b FROM t",
        "SELECT a\u{3164}b FROM t",
        "MATCH (n) RETURN n.x\u{034F}",
        "MATCH (n) WHERE n.x = $p\u{FE0F} RETURN n",
    ] {
        assert!(
            !classify_statement_mutations(ignorable_read).recognized,
            "mutations must fail closed on Default_Ignorable read {ignorable_read:?}"
        );
        assert!(
            !classify_statement_governance(ignorable_read).recognized,
            "governance must fail closed on Default_Ignorable read {ignorable_read:?}"
        );
    }

    // 11. Sub-word scanning applies to anomalous unquoted identifiers/parameters failing the
    // identifier rule AND to valid non-ASCII unquoted identifiers/parameters containing
    // non-alphanumeric code points (such as combining marks, split with the branch-base rule
    // without altering `recognized`, consuming following tokens, or entering `CALL` parsing),
    // while purely alphanumeric Unicode identifiers (e.g. CALLé, Setúbal, DROPé) and
    // quoted/backticked forms stay ordinary identifiers matching branch-base verdicts.
    let drop_combining_grave = classify_statement_mutations("DROP\u{0300} TABLE t");
    assert!(
        drop_combining_grave.contains_mutation
            && drop_combining_grave.contains_destructive_mutation
            && drop_combining_grave.mutation_clause == Some("DROP")
            && drop_combining_grave.destructive_clause == Some("DROP"),
        "combining mark after DROP must still flag DROP: {drop_combining_grave:?}"
    );
    for gov_syntax in [GovernanceSyntax::Unknown, GovernanceSyntax::Sql] {
        let drop_gov = classify_statement_governance_for_syntax("DROP\u{0300} TABLE t", gov_syntax);
        assert!(
            !drop_gov.recognized
                && drop_gov.contains_mutation
                && drop_gov.contains_destructive_mutation
                && drop_gov.destructive_clause == Some("DROP"),
            "governance({gov_syntax:?}) must flag DROP\\u{{0300}} TABLE t as destructive: {drop_gov:?}"
        );
    }

    let detach_combining_acute = classify_statement_mutations("MATCH (n) DETACH\u{0301}DELETE n");
    assert!(
        detach_combining_acute.recognized
            && detach_combining_acute.contains_mutation
            && detach_combining_acute.contains_destructive_mutation
            && detach_combining_acute.mutation_clause == Some("DETACH DELETE")
            && detach_combining_acute.destructive_clause == Some("DETACH DELETE"),
        "combining mark between DETACH and DELETE must flag DETACH DELETE: {detach_combining_acute:?}"
    );
    for gov_syntax in [GovernanceSyntax::Unknown, GovernanceSyntax::Cypher] {
        let detach_gov = classify_statement_governance_for_syntax(
            "MATCH (n) DETACH\u{0301}DELETE n",
            gov_syntax,
        );
        assert!(
            detach_gov.recognized
                && detach_gov.contains_mutation
                && detach_gov.contains_destructive_mutation
                && detach_gov.destructive_clause == Some("DETACH DELETE"),
            "governance({gov_syntax:?}) must flag DETACH\\u{{0301}}DELETE: {detach_gov:?}"
        );
    }

    let set_skipped_combining =
        classify_statement_mutations("MATCH (n) SET n.p = 1 + DETACH\u{0301}DELETE n");
    assert!(
        set_skipped_combining.recognized
            && set_skipped_combining.contains_destructive_mutation
            && set_skipped_combining.destructive_clause == Some("SET"),
        "skipped tokens inside SET must still scan combining-mark subwords: {set_skipped_combining:?}"
    );

    let leading_mark_dollar = classify_statement_mutations("DO $$\u{0300}DROP TABLE t$$");
    assert!(
        leading_mark_dollar.contains_destructive_mutation && !leading_mark_dollar.recognized,
        "leading combining mark after $$ must fail closed and flag DROP: {leading_mark_dollar:?}"
    );
    for safe_non_ascii in [
        "SELECT prénom FROM t",
        "SELECT café_delete FROM t",
        "MATCH (n:Setúbal) RETURN n",
        "SELECT Setúbal FROM t",
        "MATCH (n:Setu\u{0301}bal) RETURN n",
        "SELECT Setu\u{0301}bal FROM t",
        "MATCH (n) RETURN n.Setu\u{0301}bal",
        "MATCH (n:`DROPé`) RETURN n",
        "SELECT `DROPé` FROM t",
        "SELECT \"DROP\u{0300}\" FROM t",
        "MATCH (n:\"DROP\u{0300}\") RETURN n",
        "MATCH (n:DROPé) RETURN n",
        "MATCH (n:DROPé\u{0300}) RETURN n",
        "MATCH (n:DROP_x\u{0300}) RETURN n",
        "MATCH (n) WHERE n.x = $DROP\u{0300} RETURN n",
        "MATCH (n:SETé) RETURN n",
        "MATCH (n:DELETEé) RETURN n",
        "MATCH (n:REMOVEé) RETURN n",
        "MATCH (n:MERGEé) RETURN n",
        "MATCH (n:CREATEé) RETURN n",
        "MATCH (n) WITH n AS CALLé RETURN n",
        "MATCH (n) WITH n AS CALLe\u{0301} RETURN n",
        "MATCH (n) WITH n AS SETé RETURN n",
        "SELECT DELETEé FROM t",
    ] {
        let mut_info = classify_statement_mutations(safe_non_ascii);
        assert!(
            mut_info.recognized
                && !mut_info.contains_mutation
                && !mut_info.contains_destructive_mutation,
            "valid Unicode/backticked ident must stay non-mutating for {safe_non_ascii:?}: {mut_info:?}"
        );
        let gov_info = classify_statement_governance(safe_non_ascii);
        assert!(
            gov_info.recognized
                && !gov_info.contains_mutation
                && !gov_info.contains_destructive_mutation,
            "governance must keep valid Unicode/backticked ident recognized for {safe_non_ascii:?}: {gov_info:?}"
        );
    }

    for cypher_backtick_stmt in [
        "MATCH (n:`DROP\u{0300}`) RETURN n",
        "MATCH (n) WHERE n.x = $`DROP\u{0300}` RETURN n",
    ] {
        let cypher_backtick_nfd = classify_statement_governance_for_syntax(
            cypher_backtick_stmt,
            GovernanceSyntax::Cypher,
        );
        assert!(
            cypher_backtick_nfd.recognized
                && !cypher_backtick_nfd.contains_mutation
                && !cypher_backtick_nfd.contains_destructive_mutation,
            "Cypher governance must treat backticked {cypher_backtick_stmt:?} as QuotedIdent: {cypher_backtick_nfd:?}"
        );
    }

    let param_subword_drop =
        classify_statement_mutations("MATCH (n) WHERE n.x = $x\u{0300}DROP RETURN n");
    assert!(
        param_subword_drop.recognized
            && param_subword_drop.contains_destructive_mutation
            && param_subword_drop.destructive_clause == Some("DROP"),
        "non-initial combining-mark subword inside NamedParam must flag DROP: {param_subword_drop:?}"
    );

    let call_nfd_alias_set = "MATCH (n:ZzLexNfd {id: 1}) WITH n AS CALLe\u{0301} SET CALLe\u{0301}.p = null RETURN CALLe\u{0301}.p";
    for info in [
        classify_statement_mutations(call_nfd_alias_set),
        classify_statement_governance(call_nfd_alias_set),
        classify_statement_governance_for_syntax(call_nfd_alias_set, GovernanceSyntax::Cypher),
    ] {
        assert!(
            info.recognized
                && info.contains_mutation
                && info.contains_destructive_mutation
                && info.mutation_clause == Some("SET")
                && info.destructive_clause == Some("SET"),
            "NFD CALLe\\u{{0301}} alias before SET erasure must preserve destructive SET: {info:?}"
        );
    }

    let call_mark_alias_set = "MATCH (n) WITH n AS CALL\u{0301} SET n.p = null RETURN n";
    for info in [
        classify_statement_mutations(call_mark_alias_set),
        classify_statement_governance(call_mark_alias_set),
    ] {
        assert!(
            info.recognized
                && info.contains_mutation
                && info.contains_destructive_mutation
                && info.destructive_clause == Some("SET"),
            "CALL\\u{{0301}} alias must never enter CALL handling or swallow SET: {info:?}"
        );
    }

    // M2: CALL + accent alias must never swallow following SET/CALL clauses.
    let call_alias_set =
        "MATCH (n:ZzRevlex21 {id: 1}) WITH n AS CALLé SET CALLé.p = null RETURN CALLé.p";
    for info in [
        classify_statement_mutations(call_alias_set),
        classify_statement_governance(call_alias_set),
        classify_statement_governance_for_syntax(call_alias_set, GovernanceSyntax::Cypher),
    ] {
        assert!(
            info.recognized
                && info.contains_mutation
                && info.contains_destructive_mutation
                && info.mutation_clause == Some("SET")
                && info.destructive_clause == Some("SET"),
            "CALLé alias before SET erasure must preserve destructive SET: {info:?}"
        );
    }

    let call_alias_replace =
        "MATCH (n:ZzRevlex21 {id: 2}) WITH n AS CALLé SET CALLé = {id: 2} RETURN CALLé.p";
    let call_replace_mut = classify_statement_mutations(call_alias_replace);
    assert!(
        call_replace_mut.recognized
            && call_replace_mut.contains_destructive_mutation
            && call_replace_mut.destructive_clause == Some("SET"),
        "CALLé alias before entity replace must stay destructive SET: {call_replace_mut:?}"
    );

    let call_alias_iterate = "MATCH (n) WITH n AS CALLé CALL apoc.periodic.iterate('MATCH (n) RETURN n','CREATE (m) RETURN m',{})";
    for gov_syntax in [GovernanceSyntax::Unknown, GovernanceSyntax::Cypher] {
        let iterate_gov = classify_statement_governance_for_syntax(call_alias_iterate, gov_syntax);
        assert!(
            !iterate_gov.recognized
                && iterate_gov.contains_mutation
                && iterate_gov.contains_destructive_mutation
                && iterate_gov.mutation_clause == Some("CALL")
                && iterate_gov.destructive_clause == Some("CALL"),
            "governance must block CALLé + apoc.periodic.iterate ({gov_syntax:?}): {iterate_gov:?}"
        );
    }

    let call_alias_create_label = "MATCH (n) WITH n AS CALLé CALL db.createLabel('X')";
    for gov_syntax in [GovernanceSyntax::Unknown, GovernanceSyntax::Cypher] {
        let gov = classify_statement_governance_for_syntax(call_alias_create_label, gov_syntax);
        assert!(
            !gov.recognized
                && gov.contains_mutation
                && !gov.contains_destructive_mutation
                && gov.mutation_clause == Some("CALL"),
            "governance must refuse non-read procedure after CALLé ({gov_syntax:?}): {gov:?}"
        );
    }

    for (stmt, expected_clause, expected_destructive) in [
        ("MATCH (n) WITH n AS CALLé DELETE n", "DELETE", true),
        ("MATCH (n) WITH n AS CALLé REMOVE n.p", "REMOVE", true),
        (
            "MATCH (n) WITH n AS CALLé MERGE (m:L {id: 1})",
            "MERGE",
            false,
        ),
        ("MATCH (n) WITH n AS CALLé CREATE (m:L)", "CREATE", false),
        (
            "MATCH (n) WITH n AS SETé SET n.p = null RETURN n",
            "SET",
            true,
        ),
        (
            "MATCH (n) WITH n AS DELETEé SET n.p = null RETURN n",
            "SET",
            true,
        ),
    ] {
        let mut_info = classify_statement_mutations(stmt);
        assert!(
            mut_info.contains_mutation
                && mut_info.contains_destructive_mutation == expected_destructive
                && mut_info.mutation_clause == Some(expected_clause),
            "alias before {expected_clause} mismatch for {stmt:?}: {mut_info:?}"
        );
    }

    // Anomalous CALL\u{034F} must fail closed (recognized: false) and NEVER consume the next clause.
    let anomalous_call_set =
        classify_statement_mutations("MATCH (n) WITH n AS CALL\u{034F} SET n.p = null RETURN n");
    assert!(
        !anomalous_call_set.recognized
            && anomalous_call_set.contains_destructive_mutation
            && anomalous_call_set.destructive_clause == Some("SET"),
        "anomalous CALL must not swallow SET: {anomalous_call_set:?}"
    );
    let anomalous_call_proc = classify_statement_mutations(
        "MATCH (n) WITH n AS CALL\u{034F} CALL apoc.periodic.iterate('MATCH (n) RETURN n','CREATE (m) RETURN m',{})",
    );
    assert!(
        !anomalous_call_proc.recognized
            && anomalous_call_proc.contains_mutation
            && anomalous_call_proc.contains_destructive_mutation
            && anomalous_call_proc.destructive_clause == Some("CALL"),
        "anomalous CALL must not swallow real CALL: {anomalous_call_proc:?}"
    );
}

/// A variable or alias named `call` is an ordinary word: the clause that follows
/// it is classified instead of being consumed as a procedure name.
#[test]
fn test_classify_identifier_named_call_before_destructive_clause() {
    for (statement, clause) in [
        (
            "MATCH (n:L {id: 1}) WITH n AS call SET n.p = null RETURN call",
            "SET",
        ),
        (
            "MATCH (n:L {id: 1}) WITH n AS Call SET n.p = null RETURN call",
            "SET",
        ),
        (
            "MATCH (n:L {id: 1}) WITH n AS CALL SET n.p = null RETURN call",
            "SET",
        ),
        (
            "MATCH (n:L {id: 1}) WITH n AS `call` SET `call`.p = null",
            "SET",
        ),
        (
            "MATCH (n:L {id: 1}) WITH n AS `call`\nSET `call`.p = null",
            "SET",
        ),
        (
            "MATCH (n:L {id: 1}) WITH n AS `call` // note\nSET `call`.p = null",
            "SET",
        ),
        (
            "MATCH (n:L {id: 1}) WITH n AS `call` /* note */ SET `call`.p = null",
            "SET",
        ),
        (
            "MATCH (n:L {id: 1}) WITH n AS `call` SET `call` = {id: 1}",
            "SET",
        ),
        (
            "MATCH (n) UNWIND [1] AS call SET n.p = null RETURN n",
            "SET",
        ),
        ("MATCH (n:L {id: 1}) WITH n AS call DELETE call", "DELETE"),
        (
            "MATCH (n:L {id: 1}) WITH n AS Call DETACH DELETE call",
            "CALL",
        ),
        ("MATCH (n:L {id: 1}) WITH n AS CALL REMOVE call.p", "REMOVE"),
        (
            "MATCH (n) WITH n AS call CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'DELETE n', {})",
            "CALL",
        ),
    ] {
        let info = classify_statement_governance_for_syntax(statement, GovernanceSyntax::Cypher);
        assert!(
            info.contains_mutation,
            "{statement} must be classified as mutating: {info:?}"
        );
        assert!(
            info.contains_destructive_mutation,
            "{statement} must be classified as destructive: {info:?}"
        );
        assert_eq!(
            info.mutation_clause,
            Some(clause),
            "{statement} must be attributed to {clause}: {info:?}"
        );
        assert_eq!(
            info.destructive_clause,
            Some(clause),
            "{statement} must attribute destruction to {clause}: {info:?}"
        );
    }
}

/// The `SET` example from the task: the target is itself spelled `call`. The
/// `SET` scanner must treat that word as an assignment target, not a clause
/// boundary.
#[test]
fn test_classify_identifier_named_call_set_target_is_destructive() {
    for statement in [
        "MATCH (n:L {id: 1}) WITH n AS call SET call.p = null RETURN call",
        "MATCH (n:L {id: 1}) WITH n AS call SET call = {id: 1} RETURN call",
        "MATCH (n:L {id: 1}) WITH n AS call SET call += {p: null} RETURN call",
        "MATCH (n:L {id: 1}) WITH n AS Call SET Call.p = null RETURN Call",
        "MATCH (n:L {id: 1}) WITH n AS CALL SET CALL = {id: 1} RETURN CALL",
        "MATCH (n) SET call.p = null",
    ] {
        let info = classify_statement_mutations(statement);
        assert!(
            info.contains_mutation,
            "{statement} must be classified as mutating: {info:?}"
        );
        assert!(
            info.contains_destructive_mutation,
            "{statement} must be classified as destructive: {info:?}"
        );
        assert_eq!(
            info.mutation_clause,
            Some("SET"),
            "{statement} must be attributed to SET: {info:?}"
        );
        assert_eq!(
            info.destructive_clause,
            Some("SET"),
            "{statement} must attribute destruction to SET: {info:?}"
        );
        assert!(
            info.recognized,
            "{statement} must stay recognized: {info:?}"
        );
    }

    // A real procedure clause after a non-destructive `SET` item is unchanged.
    for statement in [
        "MATCH (n) SET n.p = 1 CALL db.labels()",
        "MATCH (n) SET n.p = 1 CALL { MATCH (m) RETURN m }",
        "MATCH (n) SET n.p = 1 RETURN n",
        "MATCH (n) WITH n AS call SET call += {id: 1} RETURN call",
    ] {
        let info = classify_statement_mutations(statement);
        assert!(
            info.contains_mutation,
            "{statement} must stay mutating: {info:?}"
        );
        assert!(
            !info.contains_destructive_mutation,
            "{statement} must stay non-destructive: {info:?}"
        );
        assert_eq!(
            info.mutation_clause,
            Some("SET"),
            "{statement} must stay attributed to SET: {info:?}"
        );
    }
}

/// `DETACH` without `DELETE` after a name spelled `call` keeps the destructive
/// verdict the classifier gave it before clause keywords were excluded from
/// procedure names.
#[test]
fn test_classify_detach_after_identifier_named_call_keeps_previous_verdict() {
    for statement in [
        "MATCH (n) WITH n AS call DETACH foo",
        "MATCH (n:Zz) WITH n AS call DETACH(1)",
        "MATCH (n:Zz) WITH n AS call DETACH;",
        "MATCH (n:Zz) WITH n AS CALL DETACH",
        "UNWIND [1] AS call DETACH YIELD x",
        "CALL db.labels() YIELD call DETACH",
    ] {
        let info = classify_statement_governance_for_syntax(statement, GovernanceSyntax::Cypher);
        assert!(
            info.contains_mutation,
            "{statement} must stay mutating: {info:?}"
        );
        assert!(
            info.contains_destructive_mutation,
            "{statement} must stay destructive: {info:?}"
        );
        assert_eq!(
            info.mutation_clause,
            Some("CALL"),
            "{statement} must keep the CALL attribution: {info:?}"
        );
        assert_eq!(
            info.destructive_clause,
            Some("CALL"),
            "{statement} must keep the CALL attribution: {info:?}"
        );
    }
}

/// A dotted `DETACH.<name>` after a name spelled `call` keeps the previous
/// verdict: the statement is mutating because of the `DETACH` word, and the
/// dotted name itself is not a known mutating procedure.
#[test]
fn test_classify_dotted_detach_after_identifier_named_call_keeps_previous_verdict() {
    for statement in [
        "MATCH (n) WITH n AS call CALL detach.p",
        "MATCH (n) WITH n AS Call CALL DETACH.p()",
        "MATCH (n:Zz) WITH n AS CALL CALL detach . foo",
        "MATCH (n:Zz) WITH n AS call\nCALL detach.labels YIELD x",
        "UNWIND [1] AS call CALL detach.p",
        "CALL db.labels() YIELD call CALL detach.p RETURN n",
    ] {
        let info = classify_statement_governance_for_syntax(statement, GovernanceSyntax::Cypher);
        assert!(
            info.contains_mutation,
            "{statement} must stay mutating: {info:?}"
        );
        assert!(
            !info.contains_destructive_mutation,
            "{statement} must stay non-destructive: {info:?}"
        );
        assert_eq!(
            info.mutation_clause,
            Some("DETACH DELETE"),
            "{statement} must keep the previous attribution: {info:?}"
        );
    }
}

/// A dotted `DETACH.<name>` in a real procedure call keeps the verdict of the
/// whole name, and a plain non-mutating dotted name is mutating like the
/// `DETACH` clause word it starts with.
#[test]
fn test_classify_dotted_detach_procedure_keeps_whole_name_verdict() {
    let info = classify_statement_mutations("CALL detach.deleteAll");
    assert!(info.contains_mutation, "{info:?}");
    assert!(info.contains_destructive_mutation, "{info:?}");
    assert_eq!(info.mutation_clause, Some("CALL"), "{info:?}");
    assert_eq!(info.destructive_clause, Some("CALL"), "{info:?}");

    let info = classify_statement_mutations("CALL detach.p");
    assert!(info.contains_mutation, "{info:?}");
    assert!(!info.contains_destructive_mutation, "{info:?}");
    assert_eq!(info.mutation_clause, Some("DETACH DELETE"), "{info:?}");
}

/// Identifier positions named `call` never start a procedure clause.
#[test]
fn test_classify_identifier_positions_named_call_are_not_procedure_clauses() {
    for statement in [
        "MATCH (n) RETURN n.call AS call",
        "MATCH (n) WHERE n.call = 1 RETURN n",
        "MATCH (n) RETURN (call)",
        "MATCH (n) RETURN {call: 1} AS m",
        "MATCH (n) RETURN coalesce(call, 1) AS v",
        "MATCH (n) WITH n AS call RETURN n",
        "CALL db.labels() YIELD call RETURN call",
    ] {
        let info = classify_statement_governance_for_syntax(statement, GovernanceSyntax::Cypher);
        assert!(
            !info.contains_mutation,
            "{statement} must not be mutating: {info:?}"
        );
        assert!(
            !info.contains_destructive_mutation,
            "{statement} must not be destructive: {info:?}"
        );
        assert!(
            info.recognized,
            "{statement} must stay recognized: {info:?}"
        );
    }
}

/// Procedure clauses keep their verdicts, including after a real alias.
#[test]
fn test_governance_procedure_clauses_unchanged_by_identifier_named_call() {
    for statement in [
        "CALL db.labels()",
        "call db.labels()",
        "CALL db.labels YIELD label RETURN label",
        "CALL db.labels() YIELD label RETURN label",
        "CALL { MATCH (n) RETURN n } RETURN n",
        "MATCH (n) CALL (n) { MATCH (n) RETURN n } RETURN n",
    ] {
        let info = classify_statement_governance_for_syntax(statement, GovernanceSyntax::Cypher);
        assert!(
            info.recognized,
            "{statement} must stay recognized as a read: {info:?}"
        );
        assert!(
            !info.contains_destructive_mutation,
            "{statement} must not be destructive: {info:?}"
        );
    }

    for statement in [
        "CALL { MATCH (n) DELETE n }",
        "MATCH (n) CALL (n) { DETACH DELETE n }",
        "CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'DELETE n', {})",
        "CALL apoc.cypher.runWrite('CREATE (n:Zz)')",
        "MATCH (n) WITH n AS call CALL apoc.periodic.iterate('MATCH (n) RETURN n', 'DELETE n', {})",
    ] {
        let info = classify_statement_governance(statement);
        assert!(
            info.contains_mutation,
            "{statement} must stay mutating: {info:?}"
        );
        assert!(
            info.contains_destructive_mutation,
            "{statement} must stay destructive: {info:?}"
        );
    }

    let alias_set = classify_statement_governance("MATCH (n) WITH n AS call SET n.p = null");
    assert!(alias_set.contains_destructive_mutation, "{alias_set:?}");
    assert_eq!(alias_set.destructive_clause, Some("SET"), "{alias_set:?}");
}

/// An unquoted identifier named like a clause keyword and containing `$` is one
/// word: it is an assignment target, not the start of the next clause.
#[test]
fn test_classify_dollar_suffixed_identifiers_named_like_clause_keywords() {
    for statement in [
        "MATCH (n) SET match$ = {id: 1}",
        "MATCH (n) SET merge$ = {id: 1}",
        "MATCH (call$:L) SET call$ = {id: 1}",
        "MATCH (call$foo:L) SET call$foo = {id: 1}",
        "MATCH (n) SET match$.p = null",
        "MATCH (n) SET merge$.p = null",
        "MATCH (n) SET call$.p = null",
        "MATCH (n) SET match$ += {p: null}",
        "MATCH (n) SET call$ += {p: null}",
        "MATCH (n) SET delete$ = 1",
        "MATCH (n) SET delete$x = 1",
        "MATCH (n) SET x$delete = 1",
        "MATCH (n) SET x$match = 1",
        "MATCH (n) SET $match = 1",
        "MATCH (n) SET match$$ = 1",
        "MATCH (n) SET `call$`.p = null",
        "MATCH (n) SET match\u{0301}$ = 1",
    ] {
        let info = classify_statement_mutations(statement);
        assert!(
            info.contains_mutation && info.contains_destructive_mutation,
            "{statement} must stay a destructive SET: {info:?}"
        );
        assert_eq!(
            info.mutation_clause,
            Some("SET"),
            "{statement} must stay attributed to SET: {info:?}"
        );
    }

    // A destructive clause word glued to `$` inside a skipped SET item keeps the
    // verdict of the token scanner it replaced.
    for statement in [
        "MATCH (n) SET delete$DELETE (m)",
        "MATCH (n) SET remove$REMOVE (m)",
    ] {
        let info = classify_statement_mutations(statement);
        assert!(
            info.contains_mutation && info.contains_destructive_mutation,
            "{statement} must keep the destructive sub-word verdict: {info:?}"
        );
    }
}

/// Legitimate `$` parameters, maps, lists, SQL placeholders and dollar quotes
/// keep the verdicts of the byte scanner.
#[test]
fn test_classify_dollar_parameters_keep_verdicts() {
    for statement in [
        "RETURN $p",
        "MATCH (n) WHERE n.x=$p RETURN n",
        "MATCH (n) WHERE n.x = $p RETURN n",
        "RETURN {id:$id}",
        "RETURN {id: $id}",
        "RETURN [$a, {k: $b}, $c]",
        "MATCH (n) WITH n, $p AS p RETURN p",
        "MATCH (n) UNWIND $xs AS x RETURN x",
        "SELECT * FROM t WHERE a = $1",
        "SELECT $1, $2 FROM t",
        "SELECT * FROM cypher('g', $$ MATCH (n) RETURN n $$) AS (x agtype)",
    ] {
        let info = classify_statement_mutations(statement);
        assert!(
            info.recognized && !info.contains_mutation && !info.contains_destructive_mutation,
            "{statement} must stay a recognized read: {info:?}"
        );
    }

    let cypher_read = classify_statement_governance_for_syntax(
        "CALL db.labels() YIELD label RETURN label",
        GovernanceSyntax::Cypher,
    );
    assert!(
        cypher_read.recognized
            && !cypher_read.contains_mutation
            && !cypher_read.contains_destructive_mutation,
        "CALL db.labels() YIELD label RETURN label must stay a recognized read: {cypher_read:?}"
    );

    for statement in [
        "SELECT $tag$DROP TABLE t$tag$",
        "MATCH (n) SET n.p = $v",
        "MATCH (n) SET n.p = null, m.q = $v",
        "MATCH (n) SET n += $props",
        "MATCH (n) SET n.p = $v, m.q = $w",
        "MATCH (n) SET n.p = $v RETURN $p",
        "SELECT * FROM cypher('g', $$ MATCH (n) DELETE n $$) AS (x agtype)",
        "SELECT * FROM cypher('g', $$ MATCH (n) SET n.p = null $$) AS (x agtype)",
    ] {
        let info = classify_statement_mutations(statement);
        assert!(
            info.contains_mutation && info.contains_destructive_mutation,
            "{statement} must stay a destructive mutation: {info:?}"
        );
    }

    let labels = classify_statement_mutations("MATCH (n) SET n:Label RETURN $p");
    assert!(
        labels.contains_mutation && !labels.contains_destructive_mutation,
        "SET labels must stay non-destructive: {labels:?}"
    );
}

/// A literal, quoted or bare `$` token between a mutating procedure name and its
/// argument list does not hide the call.
#[test]
fn test_classify_call_procedure_name_before_literal_and_dollar() {
    for statement in [
        "CALL apoc.periodic.commit''('x')",
        "CALL apoc.periodic.commit\"\"('x')",
        "CALL apoc.periodic.commit``('x')",
        "CALL apoc.periodic.commit.$('x')",
        "CALL apoc.periodic.commit $('x')",
        "MATCH (n) CALL apoc.periodic.commit''('x')",
        "MATCH (n) CALL apoc.periodic.commit\"\"('x')",
        "MATCH (n) CALL apoc.periodic.commit``('x')",
        "MATCH (n) CALL apoc.periodic.commit.$('x')",
    ] {
        let info = classify_statement_mutations(statement);
        assert!(
            info.contains_mutation
                && info.contains_destructive_mutation
                && info.mutation_clause == Some("CALL")
                && info.destructive_clause == Some("CALL"),
            "{statement} must keep the destructive CALL verdict: {info:?}"
        );
    }
}

/// Escapes that move a Cypher comment or statement boundary cannot hide the
/// clause the engine reads after decoding it.
#[test]
fn test_classify_comment_boundary_escapes_stay_destructive() {
    for (statement, clause) in [
        (r"MATCH (n) /* x \u002a\u002f DELETE n", "DELETE"),
        (
            r"MATCH (n) /* x \u002a\u002f DETACH DELETE n",
            "DETACH DELETE",
        ),
        (r"MATCH (n) /* x \u002a\u002f \u0044ELETE n", "DELETE"),
        (r"MATCH (n) /* /* */ \u0044ELETE n", "DELETE"),
        (r"MATCH (n) // note \u000aDELETE n", "DELETE"),
        (r"MATCH (n) // note \u000dDELETE n", "DELETE"),
        (r"MATCH (n) // note \u000a\u0044ELETE n", "DELETE"),
        (r"MATCH (n) // note \u000d\u0044ELETE n", "DELETE"),
    ] {
        let info = classify_statement_mutations(statement);
        assert!(
            info.contains_mutation && info.contains_destructive_mutation,
            "{statement} must stay destructive: {info:?}"
        );
        assert_eq!(
            info.destructive_clause,
            Some(clause),
            "{statement} must name the destructive clause: {info:?}"
        );
        let governance =
            classify_statement_governance_for_syntax(statement, GovernanceSyntax::Cypher);
        assert!(
            governance.contains_destructive_mutation,
            "{statement} must stay destructive for Cypher governance: {governance:?}"
        );
    }
}
