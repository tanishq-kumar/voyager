#![cfg(feature = "serde")]
//! Comprehensive integration test suite for `AstOptimizer`.

use voyager_ogm::ast::{AstNode, BinaryOp, ExecutionMode, LiteralValue, QueryAstArena};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{
    CompileOptions, Dialect, compile_with_report as compile_query_with_report,
};
use voyager_ogm::emitters::cypher::CypherEmitter;
use voyager_ogm::emitters::iso_gql::IsoGqlEmitter;
use voyager_ogm::optimizer::{AstOptimizer, OptimizationLevel, OptimizerRule};
use voyager_ogm::spec::{SpecCompileOptions, compile_with_report};
use voyager_ogm::visitor::AstVisitor;

#[test]
fn test_optimizer_multi_hop_pushdown() {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p"), vec!["Person"])
        .to(vec!["ACTED_IN"], Some("r"))
        .node(Some("m"), vec!["Movie"])
        .where_eq("p", "name", "Keanu Reeves")
        .where_eq("m", "title", "The Matrix")
        .where_gt("m", "released", 1995)
        .field("p", "name", Some("actor"))
        .field("m", "title", Some("movie"));

    let (mut arena, root) = builder.build();

    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    optimizer.optimize(&mut arena, root).unwrap();

    // 1. Check openCypher emission
    let mut cypher = CypherEmitter::new();
    let res = cypher.visit_query(&arena, root).unwrap();

    assert!(
        res.statement.contains("(p:Person {name: $__v0})"),
        "Expected inlined person name, got: {}",
        res.statement
    );
    assert!(
        res.statement.contains("(m:Movie {title: $__v1})"),
        "Expected inlined movie title, got: {}",
        res.statement
    );
    assert!(
        res.statement.contains("WHERE m.released > $__v2"),
        "Expected remaining inequality in WHERE clause, got: {}",
        res.statement
    );

    // 2. Check ISO GQL emission
    let mut gql = IsoGqlEmitter::new();
    let res_gql = gql.visit_query(&arena, root).unwrap();
    assert!(
        res_gql.statement.contains("(p:Person {name: $__v0})"),
        "Expected ISO GQL inlined person name, got: {}",
        res_gql.statement
    );
    assert!(
        res_gql.statement.contains("(m:Movie {title: $__v1})"),
        "Expected ISO GQL inlined movie title, got: {}",
        res_gql.statement
    );
}

#[test]
fn test_optimizer_aggressive_dead_variable_pruning() {
    let mut builder = QueryBuilder::new();
    // Anonymous node with auto-generated alias `_dummy_0` that is never referenced
    builder
        .match_node(Some("_dummy_0"), vec!["Temporary"])
        .to(vec!["CONNECTED_TO"], None::<&str>)
        .node(Some("p"), vec!["Person"])
        .where_eq("p", "name", "Alice")
        .field("p", "name", Some("person_name"));

    let (mut arena, root) = builder.build();

    let optimizer = AstOptimizer::new(OptimizationLevel::Aggressive);
    optimizer.optimize(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let res = cypher.visit_query(&arena, root).unwrap();

    // `_dummy_0` should be pruned to an anonymous `(:Temporary)` node!
    assert!(
        res.statement.contains("(:Temporary)"),
        "Expected pruned anonymous node pattern, got: {}",
        res.statement
    );
    assert!(
        !res.statement.contains("_dummy_0"),
        "Expected _dummy_0 to be removed, got: {}",
        res.statement
    );
}

#[test]
fn test_optimizer_branching_patterns_pushdown() {
    let mut builder = QueryBuilder::new();
    // MATCH (p:Person)-[:ACTED_IN]->(m:Movie), (p:Person)-[:DIRECTED]->(d:Movie)
    // WHERE p.city = 'London' AND m.released = 1999 AND d.genre = 'Sci-Fi' AND p.age > 30
    builder
        .match_node(Some("p"), vec!["Person"])
        .to(vec!["ACTED_IN"], Some("r1"))
        .node(Some("m"), vec!["Movie"])
        .match_node(Some("p"), vec!["Person"])
        .to(vec!["DIRECTED"], Some("r2"))
        .node(Some("d"), vec!["Movie"])
        .where_eq("p", "city", "London")
        .where_eq("m", "released", 1999)
        .where_eq("d", "genre", "Sci-Fi")
        .where_gt("p", "age", 30)
        .field("p", "name", Some("person"))
        .field("m", "title", Some("movie"))
        .field("d", "title", Some("directed_movie"));

    let (mut arena, root) = builder.build();

    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    optimizer.optimize(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let res = cypher.visit_query(&arena, root).unwrap();

    // Only the equality for d, bound by the MATCH that owns the WHERE, is hoisted;
    // p and m are bound by the earlier MATCH and stay in WHERE.
    assert!(
        !res.statement.contains("(p:Person {city: $"),
        "p.city is bound by an earlier MATCH, got: {}",
        res.statement
    );
    assert!(
        !res.statement.contains("(m:Movie {released: $"),
        "m.released is bound by an earlier MATCH, got: {}",
        res.statement
    );
    assert!(
        res.statement.contains("(d:Movie {genre: $"),
        "Expected d.genre hoisted, got: {}",
        res.statement
    );
    assert!(
        res.statement.contains("p.city = $") && res.statement.contains("m.released = $"),
        "Expected p.city and m.released to remain in WHERE, got: {}",
        res.statement
    );
    // Range inequality remains in WHERE
    assert!(
        res.statement.contains("p.age > $"),
        "Expected p.age > $ in WHERE, got: {}",
        res.statement
    );
}

#[test]
fn test_optimizer_rich_expressions_and_functions_safety() {
    use voyager_ogm::ast::BinaryOp;

    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p"), vec!["Person"])
        .to(vec!["WORKS_AT"], Some("w"))
        .node(Some("c"), vec!["Company"])
        .where_eq("c", "name", "Acme Corp");

    // Add function condition: toUpper(p.name) = 'ALICE'
    let p_name = builder.prop("p", "name");
    let fn_call = builder.function("toUpper", vec![p_name]);
    let alice_lit = builder.literal("ALICE");
    let fn_eq = builder.binary_expr(fn_call, BinaryOp::Eq, alice_lit);
    builder.where_expr(fn_eq);

    // Add arithmetic condition: (p.age + 5) >= 30
    let p_age = builder.prop("p", "age");
    let five_lit = builder.literal(5);
    let age_plus_5 = builder.math_expr(p_age, BinaryOp::Add, five_lit);
    let thirty_lit = builder.literal(30);
    let arith_gte = builder.binary_expr(age_plus_5, BinaryOp::Gte, thirty_lit);
    builder.where_expr(arith_gte);

    builder.field("p", "name", Some("name"));

    let (mut arena, root) = builder.build();

    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    optimizer.optimize(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let res = cypher.visit_query(&arena, root).unwrap();

    // 1. Company name should be hoisted into pattern property map
    assert!(
        res.statement.contains("(c:Company {name: $__v0})"),
        "Expected c.name hoisted, got: {}",
        res.statement
    );

    // 2. Function condition (toUpper) MUST NOT be hoisted into property map (would be invalid Cypher)
    assert!(
        !res.statement.contains("{name: toUpper"),
        "Function call was improperly hoisted into property map: {}",
        res.statement
    );
    assert!(
        res.statement.contains("toUpper(p.name) = $__v1"),
        "Expected function predicate in WHERE clause, got: {}",
        res.statement
    );

    // 3. Arithmetic condition MUST NOT be hoisted into property map
    assert!(
        res.statement.contains("(p.age + $__v2) >= $__v3")
            || res.statement.contains("p.age + $__v2 >= $__v3"),
        "Expected arithmetic predicate in WHERE clause, got: {}",
        res.statement
    );
}

#[test]
fn test_optimizer_anti_optimizations_and_edge_cases() {
    use voyager_ogm::ast::BinaryOp;

    // Case 1: Cross-variable equality: p1.city = p2.city
    // MUST NOT be hoisted into (p1:Person {city: p2.city}) because property maps only take constants/params!
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p1"), vec!["Person"])
        .match_node(Some("p2"), vec!["Person"]);

    let p1_city = builder.prop("p1", "city");
    let p2_city = builder.prop("p2", "city");
    let cross_eq = builder.binary_expr(p1_city, BinaryOp::Eq, p2_city);
    builder.where_expr(cross_eq);
    builder.where_eq("p2", "country", "UK");
    builder.field("p1", "name", Some("name1"));
    builder.field("p2", "name", Some("name2"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    optimizer.optimize(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let res = cypher.visit_query(&arena, root).unwrap();

    // p2.country is a constant on a variable bound by the MATCH that owns the WHERE
    assert!(
        res.statement.contains("(p2:Person {country: $__v0})"),
        "Expected p2.country hoisted, got: {}",
        res.statement
    );

    // Cross-variable equality MUST remain in WHERE clause
    assert!(
        res.statement.contains("WHERE p1.city = p2.city"),
        "Expected cross-variable equality preserved in WHERE clause, got: {}",
        res.statement
    );
    assert!(
        !res.statement.contains("{city: p2.city}"),
        "Cross-variable equality was improperly hoisted into property pattern: {}",
        res.statement
    );
}

#[test]
fn test_optimizer_functions_over_parameters_hoisting() {
    use voyager_ogm::ast::BinaryOp;

    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["User"]);

    // p.upper_name = toUpper('alice')
    let p_upper = builder.prop("p", "upper_name");
    let alice_lit = builder.literal("alice");
    let to_upper_alice = builder.function("toUpper", vec![alice_lit]);
    let eq_fn = builder.binary_expr(p_upper, BinaryOp::Eq, to_upper_alice);

    builder.where_expr(eq_fn);
    builder.field("p", "name", Some("name"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    optimizer.optimize(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let res = cypher.visit_query(&arena, root).unwrap();

    // The function over a literal/parameter is hoisted into the pattern property map!
    assert!(
        res.statement
            .contains("(p:User {upper_name: toUpper($__v0)})"),
        "Expected function over parameter hoisted into pattern map, got: {}",
        res.statement
    );
    assert!(
        !res.statement.contains("WHERE"),
        "Expected WHERE clause to be eliminated after hoisting, got: {}",
        res.statement
    );
}

#[test]
fn test_optimizer_predicate_pushdown_stops_at_with_barrier() {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p"), vec!["Person"])
        .r#with()
        .field("p", "", None::<&str>)
        .r#match()
        .node(Some("q"), vec!["Person"])
        .where_eq("p", "name", "Alice")
        .field("p", "name", Some("name"));
    let (mut arena, root) = builder.build();
    AstOptimizer::new(OptimizationLevel::Standard)
        .optimize(&mut arena, root)
        .unwrap();
    let statement = CypherEmitter::new()
        .visit_query(&arena, root)
        .unwrap()
        .statement;
    assert!(!statement.contains("(p:Person {name:"), "{statement}");
    assert!(
        statement.contains("MATCH (q:Person) WHERE p.name = $__v0"),
        "{statement}"
    );
}

#[test]
fn test_optimizer_predicate_pushdown_stops_at_unwind_barrier() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    builder.unwind_param("items", "item");
    builder
        .match_node(Some("q"), vec!["Person"])
        .where_eq("p", "name", "Alice")
        .field("p", "name", Some("name"));
    let (mut arena, root) = builder.build();
    AstOptimizer::new(OptimizationLevel::Standard)
        .optimize(&mut arena, root)
        .unwrap();
    let statement = CypherEmitter::new()
        .visit_query(&arena, root)
        .unwrap()
        .statement;
    assert!(!statement.contains("(p:Person {name:"), "{statement}");
    assert!(statement.contains("WHERE p.name = $"), "{statement}");
}

#[test]
fn test_optimizer_predicate_pushdown_stops_at_load_csv_barrier() {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p"), vec!["Person"])
        .load_csv("file:///people.csv", true, "row")
        .r#match()
        .node(Some("q"), vec!["Person"])
        .where_eq("p", "name", "Alice")
        .field("p", "name", Some("name"));
    let (mut arena, root) = builder.build();
    AstOptimizer::new(OptimizationLevel::Standard)
        .optimize(&mut arena, root)
        .unwrap();
    let statement = CypherEmitter::new()
        .visit_query(&arena, root)
        .unwrap()
        .statement;
    assert!(!statement.contains("(p:Person {name:"), "{statement}");
    assert!(statement.contains("WHERE p.name = $"), "{statement}");
}

#[test]
fn test_optimizer_predicate_pushdown_stops_at_mutation_barrier() {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p"), vec!["Person"])
        .set_property("p", "age", 30i64)
        .match_node(Some("q"), vec!["Person"])
        .where_eq("p", "name", "Alice")
        .field("p", "name", Some("name"));
    let (mut arena, root) = builder.build();
    AstOptimizer::new(OptimizationLevel::Standard)
        .optimize(&mut arena, root)
        .unwrap();
    let statement = CypherEmitter::new()
        .visit_query(&arena, root)
        .unwrap()
        .statement;
    assert!(!statement.contains("(p:Person {name:"), "{statement}");
    assert!(statement.contains("WHERE p.name = $"), "{statement}");
}

#[test]
fn test_optimizer_aggressive_pruning_keeps_variables_used_across_with() {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p"), vec!["Person"])
        .r#with()
        .field("p", "name", Some("name"))
        .r#match()
        .node(Some("q"), vec!["Person"])
        .where_eq("q", "name", "Alice")
        .r#return()
        .field("name", "", None::<&str>)
        .field("q", "name", None::<&str>);
    let (mut arena, root) = builder.try_build().unwrap();
    AstOptimizer::new(OptimizationLevel::Aggressive)
        .optimize(&mut arena, root)
        .unwrap();
    let statement = CypherEmitter::new()
        .visit_query(&arena, root)
        .unwrap()
        .statement;
    assert!(statement.contains("WITH p.name AS name"), "{statement}");
    assert!(statement.contains("RETURN name, q.name"), "{statement}");
}

#[test]
fn test_optimizer_constant_folding_integer_arithmetic() {
    use voyager_ogm::ast::{BinaryOp, LiteralValue};

    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);

    // p.age == (10 + 20)
    let p_age = builder.prop("p", "age");
    let c10 = builder.literal(10i64);
    let c20 = builder.literal(20i64);
    let sum_expr = builder.binary_expr(c10, BinaryOp::Add, c20);
    let eq_expr = builder.binary_expr(p_age, BinaryOp::Eq, sum_expr);
    builder.where_expr(eq_expr);
    builder.field("p", "name", Some("name"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    optimizer.optimize(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let res = cypher.visit_query(&arena, root).unwrap();

    // Constant folding evaluates 10 + 20 -> 30, allowing predicate pushdown to hoist {age: $__v0} where $__v0 = 30!
    assert!(
        res.statement.contains("(p:Person {age: $__v0})"),
        "Expected hoisted {{age: $__v0}}, got: {}",
        res.statement
    );
    assert_eq!(
        res.parameters.get("__v0"),
        Some(&LiteralValue::Int64(30)),
        "Expected folded parameter 30"
    );
    assert!(
        !res.statement.contains("WHERE"),
        "WHERE clause should be eliminated after hoisting, got: {}",
        res.statement
    );
}

#[test]
fn test_optimizer_constant_folding_division_by_zero_and_overflow_safety() {
    use voyager_ogm::ast::BinaryOp;

    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);

    // 1. Division by zero: p.val == 10 / 0 (must NOT panic or fold)
    let p_val = builder.prop("p", "val");
    let c10 = builder.literal(10i64);
    let c0 = builder.literal(0i64);
    let div_zero = builder.binary_expr(c10, BinaryOp::Div, c0);
    let eq_div = builder.binary_expr(p_val, BinaryOp::Eq, div_zero);

    // 2. Integer overflow: p.big == i64::MAX + 1 (must NOT panic or fold)
    let p_big = builder.prop("p", "big");
    let max_i64 = builder.literal(i64::MAX);
    let c1 = builder.literal(1i64);
    let overflow_expr = builder.binary_expr(max_i64, BinaryOp::Add, c1);
    let eq_overflow = builder.binary_expr(p_big, BinaryOp::Eq, overflow_expr);

    let and_cond = builder.binary_expr(eq_div, BinaryOp::And, eq_overflow);
    builder.where_expr(and_cond);
    builder.field("p", "name", Some("name"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    // Optimizer execution MUST NOT panic
    optimizer.optimize(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let res = cypher.visit_query(&arena, root).unwrap();

    // The division by zero and overflow expressions remain safely preserved in WHERE
    assert!(
        res.statement.contains("WHERE"),
        "Unfoldable safe expressions must remain in WHERE: {}",
        res.statement
    );
}

#[test]
fn test_optimizer_constant_folding_floats_and_type_promotion() {
    use voyager_ogm::ast::{BinaryOp, LiteralValue};

    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);

    // p.rate == 10 + 2.5 (i64 promoted to f64 -> 12.5)
    let p_rate = builder.prop("p", "rate");
    let c10 = builder.literal(10i64);
    let c2_5 = builder.literal(2.5f64);
    let add_expr = builder.binary_expr(c10, BinaryOp::Add, c2_5);
    let eq_expr = builder.binary_expr(p_rate, BinaryOp::Eq, add_expr);
    builder.where_expr(eq_expr);
    builder.field("p", "name", Some("name"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    optimizer.optimize(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let res = cypher.visit_query(&arena, root).unwrap();

    assert!(
        res.statement.contains("(p:Person {rate: $__v0})"),
        "Expected hoisted {{rate: $__v0}}, got: {}",
        res.statement
    );
    assert_eq!(
        res.parameters.get("__v0"),
        Some(&LiteralValue::Float64(12.5)),
        "Expected promoted float parameter 12.5"
    );
}

#[test]
fn test_optimizer_constant_folding_relational_and_boolean_laws() {
    use voyager_ogm::ast::BinaryOp;

    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);

    // p.age > 18 AND (10 > 5) -> p.age > 18 AND true -> p.age > 18
    let p_age = builder.prop("p", "age");
    let c18 = builder.literal(18i64);
    let age_gt_18 = builder.binary_expr(p_age, BinaryOp::Gt, c18);

    let c10 = builder.literal(10i64);
    let c5 = builder.literal(5i64);
    let ten_gt_five = builder.binary_expr(c10, BinaryOp::Gt, c5);

    let and_expr = builder.binary_expr(age_gt_18, BinaryOp::And, ten_gt_five);
    builder.where_expr(and_expr);
    builder.field("p", "name", Some("name"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    optimizer.optimize(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let res = cypher.visit_query(&arena, root).unwrap();

    // Constant 10 > 5 folded to true, then (expr AND true) simplified to expr
    assert!(
        res.statement.contains("WHERE p.age > $__v0"),
        "Expected simplified WHERE p.age > $__v0, got: {}",
        res.statement
    );
    assert!(
        !res.statement.contains("AND"),
        "Expected AND clause to be completely eliminated, got: {}",
        res.statement
    );
}

#[test]
fn test_optimizer_constant_folding_unary_and_double_negation() {
    use voyager_ogm::ast::{BinaryOp, LiteralValue, UnaryOp};

    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);

    // p.balance == -(-50) -> 50
    let p_balance = builder.prop("p", "balance");
    let neg_50 = builder.literal(-50i64);
    let double_neg = builder.unary_expr(UnaryOp::Neg, neg_50);
    let eq_expr = builder.binary_expr(p_balance, BinaryOp::Eq, double_neg);
    builder.where_expr(eq_expr);
    builder.field("p", "balance", Some("balance"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    optimizer.optimize(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let res = cypher.visit_query(&arena, root).unwrap();

    assert!(
        res.statement.contains("(p:Person {balance: $__v0})"),
        "Expected hoisted balance, got: {}",
        res.statement
    );
    assert_eq!(
        res.parameters.get("__v0"),
        Some(&LiteralValue::Int64(50)),
        "Expected folded unary negation to produce 50"
    );
}

#[test]
fn test_optimizer_constant_folding_partial_reassociation() {
    use voyager_ogm::ast::BinaryOp;

    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);

    // WHERE (p.age + 10) + 20 > 50 -> p.age + 30 > 50
    let p_age = builder.prop("p", "age");
    let c10 = builder.literal(10i64);
    let inner_add = builder.binary_expr(p_age, BinaryOp::Add, c10);
    let c20 = builder.literal(20i64);
    let outer_add = builder.binary_expr(inner_add, BinaryOp::Add, c20);
    let c50 = builder.literal(50i64);
    let gt_expr = builder.binary_expr(outer_add, BinaryOp::Gt, c50);

    builder.where_expr(gt_expr);
    builder.field("p", "name", Some("name"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    optimizer.optimize(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let res = cypher.visit_query(&arena, root).unwrap();

    // Partial reassociation evaluates 10 + 20 -> 30, resulting in (p.age + 30) > 50
    assert!(
        res.statement.contains("(p.age + $__v0) > $__v1"),
        "Expected reassociated expression (p.age + $__v0) > $__v1, got: {}",
        res.statement
    );
    assert_eq!(
        res.parameters.get("__v0"),
        Some(&voyager_ogm::ast::LiteralValue::Int64(30)),
        "Expected folded reassociated constant 30"
    );
}

#[test]
fn test_optimizer_does_not_fold_lossy_mixed_int_float_comparisons() {
    use voyager_ogm::ast::{BinaryOp, LiteralValue};
    use voyager_ogm::emitters::CypherEmitter;

    let big = 9_007_199_254_740_993i64; // 2^53 + 1
    for optimize in [true, false] {
        let mut builder = QueryBuilder::new();
        let int_lit = builder.literal(big);
        let float_lit = builder.literal(9_007_199_254_740_992.0f64);
        let eq = builder.binary_expr(int_lit, BinaryOp::Eq, float_lit);
        builder.select_expr(eq, Some("eq"));
        let (mut arena, root) = builder.build();
        if optimize {
            AstOptimizer::new(OptimizationLevel::Standard)
                .optimize(&mut arena, root)
                .unwrap();
        }

        let mut cypher = CypherEmitter::new();
        let compiled = cypher.visit_query(&arena, root).unwrap();
        assert!(
            compiled.statement.contains("$__v0 = $__v1"),
            "mixed comparison must stay for the engine when optimize={optimize}: {}",
            compiled.statement
        );
        assert_eq!(
            compiled.parameters.get("__v0"),
            Some(&LiteralValue::Int64(big)),
            "the integer must not be rounded through f64 (optimize={optimize})"
        );
    }
}

#[test]
fn test_optimizer_constant_folding_multi_dialect_parity() {
    use voyager_ogm::ast::{BinaryOp, LiteralValue};
    use voyager_ogm::emitters::sql_pgq::SqlPgqEmitter;

    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);

    // p.age > (7 * 3) -> p.age > 21
    let p_age = builder.prop("p", "age");
    let c7 = builder.literal(7i64);
    let c3 = builder.literal(3i64);
    let mul_expr = builder.binary_expr(c7, BinaryOp::Mul, c3);
    let gt_expr = builder.binary_expr(p_age, BinaryOp::Gt, mul_expr);
    builder.where_expr(gt_expr);
    builder.field("p", "name", Some("name"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    optimizer.optimize(&mut arena, root).unwrap();

    // 1. openCypher
    let mut cypher = CypherEmitter::new();
    let res_cypher = cypher.visit_query(&arena, root).unwrap();
    assert_eq!(
        res_cypher.parameters.get("__v0"),
        Some(&LiteralValue::Int64(21))
    );
    assert!(res_cypher.statement.contains("WHERE p.age > $__v0"));

    // 2. ISO GQL
    let mut gql = IsoGqlEmitter::new();
    let res_gql = gql.visit_query(&arena, root).unwrap();
    assert_eq!(
        res_gql.parameters.get("__v0"),
        Some(&LiteralValue::Int64(21))
    );
    assert!(res_gql.statement.contains("WHERE p.age > $__v0"));

    // 3. SQL:2023 PGQ
    let mut pgq = SqlPgqEmitter::new("social_network");
    let res_pgq = pgq.visit_query(&arena, root).unwrap();
    assert_eq!(
        res_pgq.parameters.get("__v0"),
        Some(&LiteralValue::Int64(21))
    );
    assert!(res_pgq.statement.contains("WHERE \"p\".\"age\" > $__v0"));
}

#[test]
fn test_optimizer_constant_folding_null_safety_multiplication_by_zero() {
    use voyager_ogm::ast::BinaryOp;

    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);

    // p.val * 0 == 0 must NOT be folded to 0 == 0, because if p.val is NULL,
    // NULL * 0 is NULL (falsy in WHERE). Folding to 0 == 0 would erroneously match NULL nodes.
    let p_val = builder.prop("p", "val");
    let c0_a = builder.literal(0i64);
    let mul_expr = builder.binary_expr(p_val, BinaryOp::Mul, c0_a);
    let c0_b = builder.literal(0i64);
    let eq_expr = builder.binary_expr(mul_expr, BinaryOp::Eq, c0_b);
    builder.where_expr(eq_expr);
    builder.field("p", "name", Some("name"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    optimizer.optimize(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let res = cypher.visit_query(&arena, root).unwrap();

    // WHERE clause MUST be preserved to evaluate runtime NULL semantics
    assert!(
        res.statement.contains("WHERE"),
        "WHERE clause must NOT be eliminated for p.val * 0: {}",
        res.statement
    );
    assert!(
        res.statement.contains("p.val * $__v0") || res.statement.contains("(p.val * $__v0)"),
        "Multiplication by zero with dynamic operand must remain intact: {}",
        res.statement
    );
}

#[test]
fn test_optimizer_sql_pgq_hoisted_predicate_preserved() {
    use voyager_ogm::ast::{BinaryOp, LiteralValue};
    use voyager_ogm::emitters::sql_pgq::SqlPgqEmitter;

    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);

    let p_name = builder.prop("p", "name");
    let c_alice = builder.literal("Alice");
    let eq_expr = builder.binary_expr(p_name, BinaryOp::Eq, c_alice);
    builder.where_expr(eq_expr);
    builder.field("p", "name", Some("name"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    optimizer.optimize(&mut arena, root).unwrap();

    let mut pgq = SqlPgqEmitter::new("social_network");
    let res_pgq = pgq.visit_query(&arena, root).unwrap();
    assert_eq!(
        res_pgq.parameters.get("__v0"),
        Some(&LiteralValue::String("Alice".to_string()))
    );
    assert!(
        res_pgq
            .statement
            .contains("(\"p\" IS \"Person\" WHERE \"p\".\"name\" = $__v0)"),
        "Hoisted predicate must be preserved in SqlPgqEmitter: {}",
        res_pgq.statement
    );
}

#[test]
fn test_optimizer_linear_clauses_constant_folding_and_variable_tracking() {
    use voyager_ogm::ast::BinaryOp;
    use voyager_ogm::emitters::iso_gql::IsoGqlEmitter;

    let mut builder = QueryBuilder::new();
    builder.match_node(Some("_n0"), vec!["Person"]);

    // Constant folding in LET: 10 + 20 -> 30
    let l10 = builder.literal(10i64);
    let l20 = builder.literal(20i64);
    let sum_expr = builder.binary_expr(l10, BinaryOp::Add, l20);
    builder.let_("total", sum_expr);

    // Constant folding and variable tracking in FILTER: _n0.age > (5 * 4) -> _n0.age > 20
    let n_age = builder.prop("_n0", "age");
    let l5 = builder.literal(5i64);
    let l4 = builder.literal(4i64);
    let mult_expr = builder.binary_expr(l5, BinaryOp::Mul, l4);
    let filter_expr = builder.binary_expr(n_age, BinaryOp::Gt, mult_expr);
    builder.filter_(filter_expr);

    let total_ident = builder.ident("total");
    builder.select_expr(total_ident, None::<&str>);

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Aggressive);
    optimizer.optimize(&mut arena, root).unwrap();

    let mut gql = IsoGqlEmitter::new();
    let res = gql.visit_query(&arena, root).unwrap();

    // Constant folding verified: $__v0 is 30, $__v1 is 20
    assert_eq!(
        res.parameters.get("__v0"),
        Some(&voyager_ogm::ast::LiteralValue::Int64(30))
    );
    assert_eq!(
        res.parameters.get("__v1"),
        Some(&voyager_ogm::ast::LiteralValue::Int64(20))
    );

    // Variable tracking verified: _n0 referenced in FILTER must NOT be pruned!
    assert!(
        res.statement.contains("MATCH (_n0:Person)"),
        "Expected _n0 to be preserved because it is used in FILTER, got: {}",
        res.statement
    );
    assert!(
        res.statement.contains("LET total = $__v0"),
        "Expected folded LET expression, got: {}",
        res.statement
    );
    assert!(
        res.statement.contains("FILTER _n0.age > $__v1"),
        "Expected folded FILTER predicate, got: {}",
        res.statement
    );
}

#[test]
fn test_optimizer_mutations_create_merge_variable_tracking() {
    let mut builder = QueryBuilder::new();
    // MATCH (_n0:Person)
    builder.match_node(Some("_n0"), vec!["Person"]);
    // CREATE (p:Company)-[:CONNECTED_TO]->(_n0)
    builder.create();
    builder
        .node(Some("c"), vec!["Company"])
        .to(vec!["CONNECTED_TO"], None::<&str>)
        .node(Some("_n0"), Vec::<&str>::new());

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Aggressive);
    optimizer.optimize(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let res = cypher.visit_query(&arena, root).unwrap();

    // _n0 was matched and referenced in CREATE: it must NOT be pruned to an anonymous node!
    assert!(
        res.statement.contains("MATCH (_n0:Person)"),
        "Expected _n0 to be preserved in MATCH because it is used in CREATE, got: {}",
        res.statement
    );
    assert!(
        res.statement
            .contains("CREATE (c:Company)-[:CONNECTED_TO]->(_n0)"),
        "Expected valid CREATE referencing _n0, got: {}",
        res.statement
    );
}

#[test]
fn test_optimizer_path_variable_aggressive_pruning() {
    use voyager_ogm::ast::PathMode;
    use voyager_ogm::emitters::iso_gql::IsoGqlEmitter;

    // Case 1: Synthetic path variable _p0 is UNREFERENCED -> must be pruned!
    let mut b1 = QueryBuilder::new();
    b1.match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], None::<&str>)
        .node(Some("b"), vec!["Person"])
        .path_mode(PathMode::Trail)
        .path_variable("_p0")
        .field("a", "name", None::<&str>);

    let (mut arena1, root1) = b1.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Aggressive);
    optimizer.optimize(&mut arena1, root1).unwrap();

    let mut gql1 = IsoGqlEmitter::new();
    let res1 = gql1.visit_query(&arena1, root1).unwrap();
    assert!(
        !res1.statement.contains("_p0 ="),
        "Expected unreferenced _p0 to be pruned, got: {}",
        res1.statement
    );
    assert!(
        res1.statement
            .contains("MATCH TRAIL (a:Person)-[:KNOWS]->(b:Person)"),
        "Expected TRAIL keyword preserved without unreferenced variable, got: {}",
        res1.statement
    );

    // Case 2: Synthetic path variable _p0 is REFERENCED -> must NOT be pruned!
    let mut b2 = QueryBuilder::new();
    b2.match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], None::<&str>)
        .node(Some("b"), vec!["Person"])
        .path_mode(PathMode::Trail)
        .path_variable("_p0");

    let p_ident = b2.ident("_p0");
    let fn_call = b2.function("path_length", vec![p_ident]);
    b2.let_("len_p", fn_call);
    let len_ident = b2.ident("len_p");
    b2.select_expr(len_ident, None::<&str>);

    let (mut arena2, root2) = b2.build();
    optimizer.optimize(&mut arena2, root2).unwrap();

    let mut gql2 = IsoGqlEmitter::new();
    let res2 = gql2.visit_query(&arena2, root2).unwrap();
    assert!(
        res2.statement
            .contains("MATCH _p0 = TRAIL (a:Person)-[:KNOWS]->(b:Person)"),
        "Expected referenced _p0 to be preserved, got: {}",
        res2.statement
    );
    assert!(
        res2.statement.contains("LET len_p = path_length(_p0)"),
        "Expected LET referencing _p0, got: {}",
        res2.statement
    );
}

#[test]
fn optimizer_walks_union_branches() {
    let mut left = QueryBuilder::new();
    left.match_node(Some("p"), vec!["Person"])
        .where_eq("p", "name", "Alice")
        .field("p", "name", Some("name"));
    let mut right = QueryBuilder::new();
    right
        .match_node(Some("p"), vec!["Employee"])
        .where_eq("p", "name", "Alice")
        .field("p", "name", Some("name"));
    left.union_all(right);

    let (mut arena, root) = left.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Aggressive);
    optimizer.optimize(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let compiled = cypher.visit_query(&arena, root).unwrap();
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Person {name: $__v0})"),
        "Expected pushdown inside the first union branch, got: {}",
        compiled.statement
    );
    assert!(
        compiled
            .statement
            .contains("MATCH (p:Employee {name: $__v1})"),
        "Expected pushdown inside the second union branch, got: {}",
        compiled.statement
    );
    assert!(
        compiled.statement.contains(" UNION ALL "),
        "Expected the union separator to survive optimization, got: {}",
        compiled.statement
    );
}

#[test]
fn test_optimizer_aggressive_keeps_variables_used_in_exists_subquery() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("_p_0"), vec!["Person"]);
    builder.match_node(Some("_dead_0"), vec!["Temporary"]);
    builder.match_node(Some("x"), vec!["Other"]);

    let subquery = builder.subquery(|q| {
        q.node_var("_p_0")
            .to_types(vec!["KNOWS"])
            .node(Some("b"), vec!["Person"]);
    });
    let exists = builder.exists_subquery(subquery);
    builder.where_expr(exists);
    builder.field("x", "name", Some("name"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Aggressive);
    let (_, report) = optimizer.optimize_with_report(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let compiled = cypher.visit_query(&arena, root).unwrap();
    assert!(
        compiled.statement.starts_with("MATCH (_p_0:Person)"),
        "EXISTS body uses _p_0, so the outer alias must survive: {}",
        compiled.statement
    );
    assert!(
        !report.changes.iter().any(|change| change.contains("_p_0")),
        "_p_0 is used inside EXISTS and must not be pruned: {:?}",
        report.changes
    );
    assert!(
        !compiled.statement.contains("_dead_0"),
        "the unreferenced _dead_0 alias must be pruned: {}",
        compiled.statement
    );
    assert!(
        report
            .changes
            .iter()
            .any(|change| change.contains("pruned unreferenced alias `_dead_0`")),
        "expected a prune report for the positive-control alias: {:?}",
        report.changes
    );
}

#[test]
fn test_optimizer_aggressive_keeps_pattern_comprehension_path_variables() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("_u_0"), vec!["Person"]);

    let path = builder.subquery(|q| {
        q.node_var("_u_0")
            .to_types(vec!["KNOWS"])
            .node(Some("f"), vec!["Person"]);
    });
    let name = builder.prop("f", "name");
    let comprehension = builder.pattern_comprehension(path, None, name);
    builder
        .r#return()
        .custom_expr(comprehension, Some("friends"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Aggressive);
    let (_, report) = optimizer.optimize_with_report(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let compiled = cypher.visit_query(&arena, root).unwrap();
    assert!(
        compiled.statement.starts_with("MATCH (_u_0:Person)"),
        "the pattern comprehension path uses _u_0, so the outer alias must survive: {}",
        compiled.statement
    );
    assert!(
        !report.changes.iter().any(|change| change.contains("_u_0")),
        "_u_0 is used inside the comprehension path and must not be pruned: {:?}",
        report.changes
    );
}

#[test]
fn test_optimizer_folds_pattern_comprehension_path_predicates() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("u"), vec!["Person"]);

    let path = builder.subquery(|q| {
        let left = q.literal(1i64);
        let right = q.literal(1i64);
        let sum = q.binary_expr(left, BinaryOp::Add, right);
        q.node_var("u")
            .to_types(vec!["KNOWS"])
            .node_with_prop_exprs(Some("f"), vec!["Person"], vec![("age", sum)]);
    });
    let name = builder.prop("f", "name");
    let comprehension = builder.pattern_comprehension(path, None, name);
    builder
        .r#return()
        .custom_expr(comprehension, Some("friends"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Aggressive);
    let (_, report) = optimizer.optimize_with_report(&mut arena, root).unwrap();

    assert!(
        report
            .changes
            .iter()
            .any(|change| change.contains("folded `Add`")),
        "the comprehension path predicate must fold: {:?}",
        report.changes
    );
    let mut cypher = CypherEmitter::new();
    let compiled = cypher.visit_query(&arena, root).unwrap();
    assert!(
        compiled
            .parameters
            .values()
            .any(|value| *value == LiteralValue::Int64(2)),
        "expected the folded literal 2 in the parameters: {:?}",
        compiled.parameters
    );
}

#[test]
fn test_optimizer_does_not_allocate_when_expression_does_not_fold() {
    let mut arena = QueryAstArena::new();
    let p = arena.alloc(AstNode::Identifier("p".to_string()));
    let age = arena.alloc(AstNode::PropertyAccess {
        target: p,
        property: "age".to_string(),
    });
    let one = arena.alloc(AstNode::Literal(LiteralValue::Int64(1)));
    let expression = arena.alloc(AstNode::BinaryExpression {
        left: age,
        op: BinaryOp::Add,
        right: one,
    });

    let before = arena.len();
    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    let folded = optimizer.fold_expression(&mut arena, expression).unwrap();

    assert_eq!(folded, expression);
    assert_eq!(
        arena.len(),
        before,
        "a no-op fold must not allocate a new arena node"
    );
}

#[test]
fn test_optimizer_without_report_does_not_record_is_not_null_fold() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let null = builder.literal(LiteralValue::Null);
    let predicate = builder.is_not_null_expr(null);
    builder.where_expr(predicate);
    builder.field("p", "name", Some("name"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::without_report(OptimizationLevel::Standard);
    let (_, report) = optimizer.optimize_with_report(&mut arena, root).unwrap();
    assert!(
        report.changes.is_empty(),
        "without_report must not allocate change messages: {:?}",
        report.changes
    );
}

#[test]
fn test_optimizer_aggressive_keeps_label_predicate_variables() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("_p"), vec!["Person"]);
    let predicate = builder.label_predicate("_p", vec!["Admin".to_string()]);
    builder.where_predicate(predicate);
    let one = builder.literal(1i64);
    builder.custom_expr(one, Some("ok"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Aggressive);
    let (_, report) = optimizer.optimize_with_report(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let compiled = cypher.visit_query(&arena, root).unwrap();
    assert!(
        compiled
            .statement
            .starts_with("MATCH (_p:Person) WHERE _p:Admin"),
        "the label predicate reads _p, so the outer alias must survive: {}",
        compiled.statement
    );
    assert!(
        !report.changes.iter().any(|change| change.contains("_p")),
        "_p is used by the label predicate and must not be pruned: {:?}",
        report.changes
    );
}

#[test]
fn test_optimizer_aggressive_keeps_variables_used_in_count_subquery() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("_p_0"), vec!["Person"]);
    builder.match_node(Some("_dead_0"), vec!["Temporary"]);
    let subquery = builder.subquery(|q| {
        q.node_var("_p_0")
            .to_types(vec!["KNOWS"])
            .node(Some("b"), vec!["Person"]);
    });
    let count = builder.count_subquery(subquery);
    builder.custom_expr(count, Some("friends"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Aggressive);
    let (_, report) = optimizer.optimize_with_report(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let compiled = cypher.visit_query(&arena, root).unwrap();
    assert!(
        compiled.statement.starts_with("MATCH (_p_0:Person)"),
        "the COUNT body uses _p_0, so the outer alias must survive: {}",
        compiled.statement
    );
    assert!(
        !report.changes.iter().any(|change| change.contains("_p_0")),
        "_p_0 is used inside COUNT and must not be pruned: {:?}",
        report.changes
    );
    assert!(
        !compiled.statement.contains("_dead_0"),
        "the unreferenced _dead_0 alias must be pruned: {}",
        compiled.statement
    );
    assert!(
        report
            .changes
            .iter()
            .any(|change| change.contains("pruned unreferenced alias `_dead_0`")),
        "expected a prune report for the positive-control alias: {:?}",
        report.changes
    );
}

#[test]
fn test_optimizer_aggressive_keeps_variables_used_in_nested_exists_subquery() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("_p_0"), vec!["Person"]);
    let subquery = builder.subquery(|q| {
        q.match_node(Some("q"), vec!["Other"]);
        let inner = q.subquery(|inner| {
            inner.node_var("_p_0").node(Some("admin"), vec!["Admin"]);
        });
        let inner_exists = q.exists_subquery(inner);
        q.where_expr(inner_exists);
    });
    let exists = builder.exists_subquery(subquery);
    builder.where_expr(exists);
    let one = builder.literal(1i64);
    builder.custom_expr(one, Some("ok"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Aggressive);
    let (_, report) = optimizer.optimize_with_report(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let compiled = cypher.visit_query(&arena, root).unwrap();
    assert!(
        compiled.statement.starts_with("MATCH (_p_0:Person)"),
        "the nested EXISTS body uses _p_0, so the outer alias must survive: {}",
        compiled.statement
    );
    assert!(
        !report.changes.iter().any(|change| change.contains("_p_0")),
        "_p_0 is used inside a nested EXISTS and must not be pruned: {:?}",
        report.changes
    );
}

#[test]
fn test_optimizer_aggressive_keeps_variables_used_in_bare_path_subquery() {
    let path = serde_json::json!([
        ["node", "_p_0", ["Person"]],
        ["edge", "outgoing", ["KNOWS"], null],
        ["node", "b", ["Person"]],
    ]);
    let spec = serde_json::json!({
        "spec_version": 1,
        "matches": [{"paths": [[["node", "_p_0", ["Person"]]]]}],
        "projections": [["expr", ["exists", path], "ok"]],
    });
    let options = SpecCompileOptions {
        graph_name: None,
        optimize: true,
        optimization_level: "aggressive".to_string(),
        use_cache: false,
        engine: None,
        engine_version: None,
    };
    let (compiled, report) = compile_with_report(&spec, "cypher", &options).unwrap();

    assert!(
        compiled
            .compiled
            .statement
            .starts_with("MATCH (_p_0:Person)"),
        "a bare-path EXISTS payload uses _p_0, so the outer alias must survive: {}",
        compiled.compiled.statement
    );
    assert!(
        !report.changes.iter().any(|change| change.contains("_p_0")),
        "_p_0 is used by the bare path and must not be pruned: {:?}",
        report.changes
    );
}

#[test]
fn test_optimizer_aggressive_keeps_variables_used_in_union_subquery() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("_p_0"), vec!["Person"]);
    let subquery = builder.subquery(|q| {
        // Rebinding the outer name counts as a use, so the conservative collector
        // keeps the alias and the statement stays a valid correlated read.
        q.match_node(Some("_p_0"), vec!["Admin"]);
        let one = q.literal(1i64);
        q.custom_expr(one, Some("ok"));

        let mut other = QueryBuilder::new();
        other.match_node(None::<&str>, vec!["Other"]);
        let one = other.literal(1i64);
        other.custom_expr(one, Some("ok"));
        q.union_all(other);
    });
    let exists = builder.exists_subquery(subquery);
    builder.where_expr(exists);
    let one = builder.literal(1i64);
    builder.custom_expr(one, Some("ok"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Aggressive);
    let (_, report) = optimizer.optimize_with_report(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let compiled = cypher.visit_query(&arena, root).unwrap();
    assert!(
        compiled.statement.starts_with("MATCH (_p_0:Person)"),
        "a UNION branch inside EXISTS uses _p_0, so the outer alias must survive: {}",
        compiled.statement
    );
    assert!(
        !report.changes.iter().any(|change| change.contains("_p_0")),
        "_p_0 is used by the UNION branch and must not be pruned: {:?}",
        report.changes
    );
}

#[test]
fn test_optimizer_aggressive_keeps_variables_read_in_union_subquery() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("_p_0"), vec!["Person"]);
    builder.match_node(Some("_dead_0"), vec!["Temporary"]);
    let subquery = builder.subquery(|q| {
        q.match_node(Some("o"), vec!["Other"]);
        let outer_name = q.prop("_p_0", "name");
        let alice = q.literal("Alice");
        let predicate = q.binary_expr(outer_name, BinaryOp::Eq, alice);
        q.where_predicate(predicate);
        let one = q.literal(1i64);
        q.custom_expr(one, Some("ok"));

        let mut other = QueryBuilder::new();
        other.match_node(Some("x"), vec!["Other"]);
        let one = other.literal(1i64);
        other.custom_expr(one, Some("ok"));
        q.union_all(other);
    });
    let exists = builder.exists_subquery(subquery);
    builder.where_expr(exists);
    let one = builder.literal(1i64);
    builder.custom_expr(one, Some("ok"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Aggressive);
    let (_, report) = optimizer.optimize_with_report(&mut arena, root).unwrap();

    let mut cypher = CypherEmitter::new();
    let compiled = cypher.visit_query(&arena, root).unwrap();
    assert!(
        compiled.statement.starts_with("MATCH (_p_0:Person)"),
        "the UNION branch reads _p_0, so the outer alias must survive: {}",
        compiled.statement
    );
    assert!(
        !report.changes.iter().any(|change| change.contains("_p_0")),
        "_p_0 is read by the UNION branch and must not be pruned: {:?}",
        report.changes
    );
    assert!(
        !compiled.statement.contains("_dead_0"),
        "the unreferenced _dead_0 alias must be pruned: {}",
        compiled.statement
    );
    assert!(
        report
            .changes
            .iter()
            .any(|change| change.contains("pruned unreferenced alias `_dead_0`")),
        "expected a prune report for the positive-control alias: {:?}",
        report.changes
    );
}

#[test]
fn test_optimizer_no_op_preserves_handles_for_case_comprehension_and_function() {
    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);

    let mut case_arena = QueryAstArena::new();
    let case_target = case_arena.alloc(AstNode::Identifier("p".to_string()));
    let active = case_arena.alloc(AstNode::PropertyAccess {
        target: case_target,
        property: "active".to_string(),
    });
    let name_target = case_arena.alloc(AstNode::Identifier("p".to_string()));
    let name = case_arena.alloc(AstNode::PropertyAccess {
        target: name_target,
        property: "name".to_string(),
    });
    let alias = case_arena.alloc(AstNode::Identifier("p".to_string()));
    let case = case_arena.alloc(AstNode::CaseExpression {
        operand: None,
        when_then_branches: vec![(active, name)],
        else_branch: Some(alias),
    });
    let before = case_arena.len();
    let folded = optimizer.fold_expression(&mut case_arena, case).unwrap();
    assert_eq!(folded, case);
    assert_eq!(
        case_arena.len(),
        before,
        "a no-op CASE fold must not allocate a new arena node"
    );

    let mut comprehension_arena = QueryAstArena::new();
    let tags_target = comprehension_arena.alloc(AstNode::Identifier("p".to_string()));
    let tags = comprehension_arena.alloc(AstNode::PropertyAccess {
        target: tags_target,
        property: "tags".to_string(),
    });
    let item = comprehension_arena.alloc(AstNode::Identifier("x".to_string()));
    let comprehension = comprehension_arena.alloc(AstNode::ListComprehension {
        variable: "x".to_string(),
        list_expression: tags,
        where_filter: None,
        map_expression: Some(item),
    });
    let before = comprehension_arena.len();
    let folded = optimizer
        .fold_expression(&mut comprehension_arena, comprehension)
        .unwrap();
    assert_eq!(folded, comprehension);
    assert_eq!(
        comprehension_arena.len(),
        before,
        "a no-op list comprehension fold must not allocate a new arena node"
    );

    let mut function_arena = QueryAstArena::new();
    let argument_target = function_arena.alloc(AstNode::Identifier("p".to_string()));
    let argument = function_arena.alloc(AstNode::PropertyAccess {
        target: argument_target,
        property: "name".to_string(),
    });
    let function = function_arena.alloc(AstNode::FunctionCall {
        name: "toLower".to_string(),
        arguments: vec![argument],
    });
    let before = function_arena.len();
    let folded = optimizer
        .fold_expression(&mut function_arena, function)
        .unwrap();
    assert_eq!(folded, function);
    assert_eq!(
        function_arena.len(),
        before,
        "a no-op function fold must not allocate a new arena node"
    );
}

#[test]
fn test_optimizer_walks_case_property_access_and_procedure_arguments() {
    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    let mut arena = QueryAstArena::new();

    let left = arena.alloc(AstNode::Literal(LiteralValue::Int64(1)));
    let right = arena.alloc(AstNode::Literal(LiteralValue::Int64(1)));
    let sum = arena.alloc(AstNode::BinaryExpression {
        left,
        op: BinaryOp::Add,
        right,
    });
    let access = arena.alloc(AstNode::PropertyAccess {
        target: sum,
        property: "x".to_string(),
    });
    let folded = optimizer.fold_expression(&mut arena, access).unwrap();
    match arena.get(folded).unwrap() {
        AstNode::PropertyAccess { target, .. } => assert!(matches!(
            arena.get(*target).unwrap(),
            AstNode::Literal(LiteralValue::Int64(2))
        )),
        other => panic!("expected a PropertyAccess, got {other:?}"),
    }

    let left = arena.alloc(AstNode::Literal(LiteralValue::Int64(2)));
    let right = arena.alloc(AstNode::Literal(LiteralValue::Int64(2)));
    let then_branch = arena.alloc(AstNode::BinaryExpression {
        left,
        op: BinaryOp::Add,
        right,
    });
    let left = arena.alloc(AstNode::Literal(LiteralValue::Int64(1)));
    let right = arena.alloc(AstNode::Literal(LiteralValue::Int64(1)));
    let when_branch = arena.alloc(AstNode::BinaryExpression {
        left,
        op: BinaryOp::Add,
        right,
    });
    let case = arena.alloc(AstNode::CaseExpression {
        operand: None,
        when_then_branches: vec![(when_branch, then_branch)],
        else_branch: None,
    });
    let folded = optimizer.fold_expression(&mut arena, case).unwrap();
    match arena.get(folded).unwrap() {
        AstNode::CaseExpression {
            when_then_branches, ..
        } => {
            assert_eq!(when_then_branches.len(), 1);
            let (when_handle, then_handle) = when_then_branches[0];
            assert!(matches!(
                arena.get(when_handle).unwrap(),
                AstNode::Literal(LiteralValue::Int64(2))
            ));
            assert!(matches!(
                arena.get(then_handle).unwrap(),
                AstNode::Literal(LiteralValue::Int64(4))
            ));
        }
        other => panic!("expected a CaseExpression, got {other:?}"),
    }

    let left = arena.alloc(AstNode::Literal(LiteralValue::Int64(3)));
    let right = arena.alloc(AstNode::Literal(LiteralValue::Int64(3)));
    let argument = arena.alloc(AstNode::BinaryExpression {
        left,
        op: BinaryOp::Add,
        right,
    });
    let call = arena.alloc(AstNode::ProcedureCall {
        execution_mode: ExecutionMode::Normal,
        namespace: None,
        procedure: "test.proc".to_string(),
        arguments: vec![argument],
        yield_items: Vec::new(),
    });
    let folded = optimizer.fold_expression(&mut arena, call).unwrap();
    match arena.get(folded).unwrap() {
        AstNode::ProcedureCall { arguments, .. } => {
            assert_eq!(arguments.len(), 1);
            assert!(matches!(
                arena.get(arguments[0]).unwrap(),
                AstNode::Literal(LiteralValue::Int64(6))
            ));
        }
        other => panic!("expected a ProcedureCall, got {other:?}"),
    }
}

#[test]
fn test_optimizer_constant_true_case_report_matches_historical_order() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let truth = builder.literal(true);
    let one = builder.literal(1i64);
    let left = builder.literal(2i64);
    let right = builder.literal(3i64);
    let else_value = builder.binary_expr(left, BinaryOp::Add, right);
    let case = builder.case_when(None, vec![(truth, one)], Some(else_value));
    builder.custom_expr(case, Some("v"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    let (_, report) = optimizer.optimize_with_report(&mut arena, root).unwrap();

    assert_eq!(
        report.changes,
        vec!["constant_folding: folded CASE constant `WHEN true` branch"],
        "a constant true WHEN discards the else arm, so it must not be folded or reported"
    );
    let mut cypher = CypherEmitter::new();
    let compiled = cypher.visit_query(&arena, root).unwrap();
    assert_eq!(compiled.statement, "MATCH (p:Person) RETURN $__v0 AS v");
}

#[test]
fn test_optimizer_constant_false_case_report_matches_historical_order() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let falsy = builder.literal(false);
    let left = builder.literal(1i64);
    let right = builder.literal(1i64);
    let then_value = builder.binary_expr(left, BinaryOp::Add, right);
    let left = builder.literal(2i64);
    let right = builder.literal(3i64);
    let else_value = builder.binary_expr(left, BinaryOp::Add, right);
    let case = builder.case_when(None, vec![(falsy, then_value)], Some(else_value));
    builder.custom_expr(case, Some("v"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    let (_, report) = optimizer.optimize_with_report(&mut arena, root).unwrap();

    assert_eq!(
        report.changes,
        vec![
            "constant_folding: folded `Add` literal expression -> `Int64(2)`",
            "constant_folding: pruned unreachable CASE `WHEN false` branch",
            "constant_folding: folded `Add` literal expression -> `Int64(5)`",
            "constant_folding: collapsed empty CASE to ELSE branch",
        ],
        "a false branch is folded before it is discarded, then the else arm folds"
    );
    let mut cypher = CypherEmitter::new();
    let compiled = cypher.visit_query(&arena, root).unwrap();
    assert_eq!(compiled.statement, "MATCH (p:Person) RETURN $__v0 AS v");
}

#[test]
fn test_optimizer_simple_case_operand_report_matches_historical_order() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let left = builder.literal(1i64);
    let right = builder.literal(1i64);
    let operand = builder.binary_expr(left, BinaryOp::Add, right);
    let when = builder.literal(2i64);
    let then = builder.literal(10i64);
    let left = builder.literal(3i64);
    let right = builder.literal(4i64);
    let else_value = builder.binary_expr(left, BinaryOp::Add, right);
    let case = builder.case_when(Some(operand), vec![(when, then)], Some(else_value));
    builder.custom_expr(case, Some("v"));

    let (mut arena, root) = builder.build();
    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    let (_, report) = optimizer.optimize_with_report(&mut arena, root).unwrap();

    assert_eq!(
        report.changes,
        vec![
            "constant_folding: folded `Add` literal expression -> `Int64(2)`",
            "constant_folding: folded `Add` literal expression -> `Int64(7)`",
        ],
        "a simple CASE folds its constant operand and its else arm"
    );
}

#[test]
fn test_optimizer_simple_case_folds_operand_and_else() {
    let optimizer = AstOptimizer::new(OptimizationLevel::Standard);
    let mut arena = QueryAstArena::new();

    let left = arena.alloc(AstNode::Literal(LiteralValue::Int64(1)));
    let right = arena.alloc(AstNode::Literal(LiteralValue::Int64(1)));
    let operand = arena.alloc(AstNode::BinaryExpression {
        left,
        op: BinaryOp::Add,
        right,
    });
    let when = arena.alloc(AstNode::Literal(LiteralValue::Int64(2)));
    let then = arena.alloc(AstNode::Literal(LiteralValue::Int64(10)));
    let left = arena.alloc(AstNode::Literal(LiteralValue::Int64(3)));
    let right = arena.alloc(AstNode::Literal(LiteralValue::Int64(4)));
    let else_branch = arena.alloc(AstNode::BinaryExpression {
        left,
        op: BinaryOp::Add,
        right,
    });
    let case = arena.alloc(AstNode::CaseExpression {
        operand: Some(operand),
        when_then_branches: vec![(when, then)],
        else_branch: Some(else_branch),
    });

    let folded = optimizer.fold_expression(&mut arena, case).unwrap();
    match arena.get(folded).unwrap() {
        AstNode::CaseExpression {
            operand: Some(operand),
            else_branch: Some(else_branch),
            ..
        } => {
            assert!(matches!(
                arena.get(*operand).unwrap(),
                AstNode::Literal(LiteralValue::Int64(2))
            ));
            assert!(matches!(
                arena.get(*else_branch).unwrap(),
                AstNode::Literal(LiteralValue::Int64(7))
            ));
        }
        other => panic!("expected a CaseExpression with operand and else, got {other:?}"),
    }
}

fn report_options(disabled_rules: Vec<OptimizerRule>) -> CompileOptions {
    CompileOptions::default()
        .with_optimization_report(true)
        .with_disabled_rules(disabled_rules)
}

#[test]
fn test_disabled_constant_folding_rule_is_skipped() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let one = builder.literal(1i64);
    let two = builder.literal(2i64);
    let sum = builder.binary_expr(one, BinaryOp::Add, two);
    builder.r#return().select_expr(sum, Some("v"));

    let options = report_options(vec![OptimizerRule::ConstantFolding]);
    let (compiled, report) =
        compile_query_with_report(builder, Dialect::Cypher, &options).expect("compile");

    assert!(
        !report
            .changes
            .iter()
            .any(|change| change.starts_with("constant_folding")),
        "a disabled rule must not record a report entry: {:?}",
        report.changes
    );
    assert!(
        compiled.statement.contains("$__v0 + $__v1"),
        "the literal sum must stay unfolded: {}",
        compiled.statement
    );
}

#[test]
fn test_disabled_predicate_pushdown_rule_is_skipped() {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("p"), vec!["Person"])
        .where_eq("p", "city", "Paris")
        .field("p", "name", Some("name"));

    let options = report_options(vec![OptimizerRule::PredicatePushdown]);
    let (compiled, report) =
        compile_query_with_report(builder, Dialect::Cypher, &options).expect("compile");

    assert!(
        !report
            .changes
            .iter()
            .any(|change| change.starts_with("predicate_pushdown")),
        "a disabled rule must not record a report entry: {:?}",
        report.changes
    );
    assert!(
        compiled.statement.contains("WHERE p.city = $__v0")
            && !compiled.statement.contains("{city:"),
        "the equality must stay in WHERE: {}",
        compiled.statement
    );
}

#[test]
fn test_disabled_dead_variable_pruning_rule_is_skipped() {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("_dummy_0"), vec!["Temporary"])
        .to(vec!["CONNECTED_TO"], None::<&str>)
        .node(Some("p"), vec!["Person"])
        .field("p", "name", Some("person_name"));

    let options = CompileOptions::default()
        .with_optimization_level(OptimizationLevel::Aggressive)
        .with_disabled_rules(vec![OptimizerRule::DeadVariablePruning])
        .with_optimization_report(true);
    let (compiled, report) =
        compile_query_with_report(builder, Dialect::Cypher, &options).expect("compile");

    assert!(
        !report
            .changes
            .iter()
            .any(|change| change.starts_with("dead_variable_pruning")),
        "a disabled rule must not record a report entry: {:?}",
        report.changes
    );
    assert!(
        compiled.statement.contains("_dummy_0"),
        "the unused alias must survive when pruning is disabled: {}",
        compiled.statement
    );
}

#[test]
fn test_disabled_constant_folding_rule_is_skipped_by_fold_expression() {
    let mut arena = QueryAstArena::new();
    let one = arena.alloc(AstNode::Literal(LiteralValue::Int64(1)));
    let two = arena.alloc(AstNode::Literal(LiteralValue::Int64(2)));
    let sum = arena.alloc(AstNode::BinaryExpression {
        left: one,
        op: BinaryOp::Add,
        right: two,
    });

    let optimizer = AstOptimizer::new(OptimizationLevel::Standard)
        .with_disabled_rules([OptimizerRule::ConstantFolding]);
    let folded = optimizer.fold_expression(&mut arena, sum).unwrap();

    assert_eq!(
        folded, sum,
        "a disabled ConstantFolding rule must leave fold_expression unchanged"
    );
    assert!(matches!(
        arena.get(folded).unwrap(),
        AstNode::BinaryExpression {
            op: BinaryOp::Add,
            ..
        }
    ));
}

#[test]
fn test_nondeterministic_namespaced_clock_equality_is_not_hoisted() {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], None::<&str>)
        .node(Some("b"), vec!["Person"]);
    let born = builder.prop("b", "born");
    let realtime = builder.function("datetime.realtime", Vec::new());
    let equality = builder.binary_expr(born, BinaryOp::Eq, realtime);
    builder.where_expr(equality);
    builder.field("a", "name", Some("name"));

    let (mut arena, root) = builder.build();
    AstOptimizer::new(OptimizationLevel::Standard)
        .optimize(&mut arena, root)
        .expect("optimize");
    let mut cypher = CypherEmitter::new();
    let compiled = cypher.visit_query(&arena, root).expect("emit");

    assert!(
        compiled
            .statement
            .contains("WHERE b.born = datetime.realtime()"),
        "a namespaced clock predicate must stay in its own MATCH: {}",
        compiled.statement
    );
    assert!(
        !compiled.statement.contains("(b:Person {born:"),
        "a namespaced clock predicate must never be hoisted: {}",
        compiled.statement
    );
}

#[test]
fn test_nondeterministic_namespaced_now_equality_is_not_hoisted() {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], None::<&str>)
        .node(Some("b"), vec!["Person"]);
    let score = builder.prop("b", "score");
    let now = builder.function("pg_catalog.now", Vec::new());
    let equality = builder.binary_expr(score, BinaryOp::Eq, now);
    builder.where_expr(equality);
    builder.field("a", "name", Some("name"));

    let (mut arena, root) = builder.build();
    AstOptimizer::new(OptimizationLevel::Standard)
        .optimize(&mut arena, root)
        .expect("optimize");
    let mut cypher = CypherEmitter::new();
    let compiled = cypher.visit_query(&arena, root).expect("emit");

    assert!(
        compiled
            .statement
            .contains("WHERE b.score = pg_catalog.now()"),
        "a namespaced clock predicate must stay in its own MATCH: {}",
        compiled.statement
    );
    assert!(
        !compiled.statement.contains("(b:Person {score:"),
        "a namespaced clock predicate must never be hoisted: {}",
        compiled.statement
    );
}

#[test]
fn test_nondeterministic_equality_is_not_hoisted_into_earlier_match() {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], None::<&str>)
        .node(Some("b"), vec!["Person"]);
    let score = builder.prop("b", "score");
    let random = builder.function("rand", Vec::new());
    let equality = builder.binary_expr(score, BinaryOp::Eq, random);
    builder.where_expr(equality);
    builder.field("a", "name", Some("name"));

    let (mut arena, root) = builder.build();
    AstOptimizer::new(OptimizationLevel::Standard)
        .optimize(&mut arena, root)
        .expect("optimize");
    let mut cypher = CypherEmitter::new();
    let compiled = cypher.visit_query(&arena, root).expect("emit");

    assert!(
        compiled.statement.contains("WHERE b.score = rand()"),
        "the random predicate must stay in its own MATCH: {}",
        compiled.statement
    );
    assert!(
        !compiled.statement.contains("(b:Person {score:"),
        "a non-deterministic predicate must never be hoisted into a pattern: {}",
        compiled.statement
    );
}

#[test]
fn test_deterministic_temporal_equality_is_hoisted() {
    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], None::<&str>)
        .node(Some("b"), vec!["Person"]);
    let since = builder.prop("b", "since");
    let date_arg = builder.literal("2020-01-01");
    let date = builder.function("date", vec![date_arg]);
    let equality = builder.binary_expr(since, BinaryOp::Eq, date);
    builder.where_expr(equality);
    builder.field("a", "name", Some("name"));

    let (mut arena, root) = builder.build();
    AstOptimizer::new(OptimizationLevel::Standard)
        .optimize(&mut arena, root)
        .expect("optimize");
    let mut cypher = CypherEmitter::new();
    let compiled = cypher.visit_query(&arena, root).expect("emit");

    assert!(
        compiled.statement.contains("(b:Person {since: date("),
        "a deterministic temporal call with an argument must stay hoistable: {}",
        compiled.statement
    );
    assert!(
        !compiled.statement.contains("WHERE b.since ="),
        "the deterministic predicate should have been pushed into the pattern: {}",
        compiled.statement
    );
}
