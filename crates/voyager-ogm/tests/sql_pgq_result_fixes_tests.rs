//! Offline emission and contract tests for SQL/PGQ and DuckPGQ fixes.

use voyager_ogm::ast::{BinaryOp, LiteralValue};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::emitters::sql_pgq::SqlPgqEmitter;
use voyager_ogm::visitor::AstVisitor;
use voyager_ogm::{CompiledQuery, ErrorCode};

fn compile(builder: QueryBuilder, duck: bool) -> CompiledQuery {
    let (arena, root) = builder.build();
    let mut emitter = if duck {
        SqlPgqEmitter::new("g").for_duckpgq()
    } else {
        SqlPgqEmitter::new("g")
    };
    emitter.visit_query(&arena, root).unwrap()
}

fn compile_membership(op: BinaryOp, right: LiteralValue, duck: bool) -> CompiledQuery {
    let mut builder = QueryBuilder::new();
    let id = builder.prop("p", "id");
    let right = builder.literal(right);
    let predicate = builder.binary_expr(id, op, right);
    builder
        .match_node(Some("p"), vec!["Person"])
        .where_predicate(predicate)
        .field("p", "id", None::<String>);
    compile(builder, duck)
}

#[test]
fn sql_pgq_membership_null_and_literal_value_lists() {
    for op in [BinaryOp::In, BinaryOp::NotIn] {
        for duck in [false, true] {
            let compiled = compile_membership(op, LiteralValue::Null, duck);
            assert!(
                compiled.statement.contains("WHERE NULL COLUMNS"),
                "{duck}: {}",
                compiled.statement
            );
        }

        let literal_empty = compile_membership(op, LiteralValue::List(vec![]), false);
        let expected = if op == BinaryOp::NotIn {
            "TRUE"
        } else {
            "FALSE"
        };
        assert!(
            literal_empty
                .statement
                .contains(&format!("WHERE {expected} COLUMNS")),
            "{}",
            literal_empty.statement
        );
    }

    let literal_list = compile_membership(
        BinaryOp::NotIn,
        LiteralValue::List(vec![
            LiteralValue::String("a".into()),
            LiteralValue::String("b".into()),
        ]),
        false,
    );
    assert!(
        literal_list
            .statement
            .contains("WHERE \"p\".\"id\" NOT IN ($__v0, $__v1) COLUMNS"),
        "{}",
        literal_list.statement
    );
    assert_eq!(literal_list.parameters.len(), 2);
}

#[test]
fn sql_pgq_duckpgq_membership_guards_a_null_parameter() {
    for (op, expected) in [
        (BinaryOp::In, "\"p\".\"id\" = ANY($names)"),
        (BinaryOp::NotIn, "\"p\".\"id\" <> ALL($names)"),
    ] {
        let mut builder = QueryBuilder::new();
        let id = builder.prop("p", "id");
        let param = builder.param("names");
        let predicate = builder.binary_expr(id, op, param);
        builder
            .match_node(Some("p"), vec!["Person"])
            .where_predicate(predicate)
            .field("p", "id", None::<String>);
        let duck = compile(builder, true);
        assert!(
            duck.statement.contains(&format!(
                "CASE WHEN ($names) IS NULL THEN NULL ELSE {expected} END"
            )),
            "{}",
            duck.statement
        );

        let mut builder = QueryBuilder::new();
        let id = builder.prop("p", "id");
        let param = builder.param("names");
        let predicate = builder.binary_expr(id, op, param);
        builder
            .match_node(Some("p"), vec!["Person"])
            .where_predicate(predicate)
            .field("p", "id", None::<String>);
        let pg = compile(builder, false);
        assert!(pg.statement.contains(expected), "{}", pg.statement);
        assert!(!pg.statement.contains("CASE WHEN"), "{}", pg.statement);
    }
}

#[test]
fn sql_pgq_to_integer_and_to_float_lowering() {
    let mut builder = QueryBuilder::new();
    let age_str = builder.prop("p", "age_str");
    let age = builder.prop("p", "age");
    let to_int = builder.function("toInteger", vec![age_str]);
    let to_float = builder.function("toFloat", vec![age]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .select_expr(to_int, Some("i"))
        .select_expr(to_float, Some("f"));
    let for_duck = || {
        // Rebuild because the arena is consumed by build().
        let mut builder = QueryBuilder::new();
        let age_str = builder.prop("p", "age_str");
        let age = builder.prop("p", "age");
        let to_int = builder.function("toInteger", vec![age_str]);
        let to_float = builder.function("toFloat", vec![age]);
        builder
            .match_node(Some("p"), vec!["Person"])
            .select_expr(to_int, Some("i"))
            .select_expr(to_float, Some("f"));
        builder
    };

    let duck = compile(for_duck(), true);
    assert!(
        duck.statement
            .contains("WHEN typeof(v) = 'VARCHAR' OR typeof(v) LIKE 'DECIMAL%'"),
        "{}",
        duck.statement
    );
    assert!(
        duck.statement.contains(
            "FROM (SELECT v, CAST(v AS VARCHAR) AS t, TRY_CAST(t AS DECIMAL(38,19)) AS d, TRY_CAST(v AS DOUBLE) AS dv, "
        ),
        "{}",
        duck.statement
    );
    assert!(
        duck.statement.contains("WHEN NOT t ~ '^[+-]?"),
        "{}",
        duck.statement
    );
    assert!(!duck.statement.contains("LATERAL"), "{}", duck.statement);
    assert!(
        duck.statement
            .contains("WHEN typeof((\"p\".\"age\")) = 'VARCHAR'"),
        "{}",
        duck.statement
    );
    assert!(
        duck.statement
            .contains("TRY_CAST((\"p\".\"age\") AS DOUBLE)"),
        "{}",
        duck.statement
    );

    let pg = compile(builder, false);
    assert!(pg.statement.contains("pg_typeof(("), "{}", pg.statement);
    assert!(
        pg.statement
            .contains("pg_typeof((\"p\".\"age_str\")) IN ('smallint'::regtype"),
        "{}",
        pg.statement
    );
    assert!(
        pg.statement.contains(
            "WHEN CAST((\"p\".\"age_str\") AS TEXT) !~ '^[+-]?([0-9]+(\\.[0-9]*)?|\\.[0-9]+)([eE][+-]?[0-9]+)?$'"
        ),
        "{}",
        pg.statement
    );
    assert!(
        pg.statement
            .contains("pg_input_is_valid((CAST((\"p\".\"age_str\") AS TEXT)), 'numeric')"),
        "{}",
        pg.statement
    );
    assert!(
        !pg.statement.contains("rpad(left(ltrim("),
        "{}",
        pg.statement
    );
    assert!(
        pg.statement.contains("CAST(9223372036854775807 AS BIGINT)"),
        "{}",
        pg.statement
    );
    assert!(
        pg.statement
            .contains("'^[ \\t\\n\\r\\f\\v]*([+-]?([0-9]+(\\.[0-9]*)?|\\.[0-9]+)([eE][+-]?[0-9]+)?|NaN|[+-]?Infinity)[ \\t\\n\\r\\f\\v]*$'"),
        "{}",
        pg.statement
    );

    let mut builder = QueryBuilder::new();
    let flag = builder.literal(LiteralValue::Bool(true));
    let to_int = builder.function("toInteger", vec![flag]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .select_expr(to_int, Some("i"));
    let pg_bool = compile(builder, false);
    assert!(
        pg_bool.statement.contains("CAST(1 AS BIGINT) AS \"i\""),
        "{}",
        pg_bool.statement
    );
    assert!(pg_bool.parameters.is_empty(), "{:?}", pg_bool.parameters);

    let mut builder = QueryBuilder::new();
    let names = builder.param("flag");
    let to_int = builder.function("toInteger", vec![names]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .select_expr(to_int, Some("i"));
    let pg_param = compile(builder, false);
    assert!(
        pg_param.statement.contains("((ARRAY[$flag])[1])"),
        "{}",
        pg_param.statement
    );
    assert!(
        pg_param
            .statement
            .contains("pg_typeof(((ARRAY[$flag])[1]))"),
        "{}",
        pg_param.statement
    );
    assert!(
        !pg_param.statement.contains("(SELECT"),
        "{}",
        pg_param.statement
    );
}

#[test]
fn sql_pgq_to_integer_string_literals_fold_exactly_and_raise_on_overflow() {
    fn compile_literal(value: &str, duck: bool) -> CompiledQuery {
        let mut builder = QueryBuilder::new();
        let literal = builder.literal(value);
        let call = builder.function("toInteger", vec![literal]);
        builder
            .match_node(Some("p"), vec!["Person"])
            .select_expr(call, Some("v"));
        compile(builder, duck)
    }

    for (value, expected) in [
        ("9223372036854775807", "CAST(9223372036854775807 AS BIGINT)"),
        (
            "9223372036854775807.0",
            "CAST(9223372036854775807 AS BIGINT)",
        ),
        (
            "-9223372036854775808.0",
            "CAST(-9223372036854775808 AS BIGINT)",
        ),
        (
            "-9223372036854775807.9",
            "CAST(-9223372036854775807 AS BIGINT)",
        ),
        (
            "9.223372036854775e18",
            "CAST(9223372036854775000 AS BIGINT)",
        ),
        ("1e-400", "CAST(0 AS BIGINT)"),
        (".5", "CAST(0 AS BIGINT)"),
        ("1.", "CAST(1 AS BIGINT)"),
        (" 12 ", "CAST(NULL AS BIGINT)"),
        ("true", "CAST(NULL AS BIGINT)"),
        ("abc", "CAST(NULL AS BIGINT)"),
        ("1e400000000000000000", "CAST(NULL AS BIGINT)"),
        ("1e-2147483648", "CAST(NULL AS BIGINT)"),
    ] {
        for duck in [false, true] {
            let compiled = compile_literal(value, duck);
            assert!(
                compiled.statement.contains(expected),
                "{value} duck={duck}: {}",
                compiled.statement
            );
        }
    }

    for value in [
        "1e400",
        "9223372036854775808",
        "-9223372036854775809",
        "9223372036854775807.9",
        "-9223372036854775808.4",
        "9.223372036854776e18",
        "1e400000",
        "1e2147483648",
    ] {
        let pg = compile_literal(value, false);
        assert!(
            pg.statement.contains(&format!("CAST('{value}' AS BIGINT)")),
            "{value}: {}",
            pg.statement
        );
        let duck = compile_literal(value, true);
        assert!(
            duck.statement
                .contains("error('integer value out of range')"),
            "{value}: {}",
            duck.statement
        );
    }

    for (value, expected) in [
        (9223372036854774784.0, "CAST(9223372036854774784 AS BIGINT)"),
        (9223372036854775808.0, "CAST(9223372036854775807 AS BIGINT)"),
        (
            -9223372036854775808.0,
            "CAST(-9223372036854775808 AS BIGINT)",
        ),
    ] {
        let mut builder = QueryBuilder::new();
        let literal = builder.literal(value);
        let call = builder.function("toInteger", vec![literal]);
        builder
            .match_node(Some("p"), vec!["Person"])
            .select_expr(call, Some("v"));
        let compiled = compile(builder, false);
        assert!(
            compiled.statement.contains(expected),
            "{value}: {}",
            compiled.statement
        );
    }
}

#[test]
fn sql_pgq_numeric_dispatch_separates_double_numeric_and_decimal() {
    let mut builder = QueryBuilder::new();
    let age_str = builder.prop("p", "age_str");
    let call = builder.function("toInteger", vec![age_str]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .select_expr(call, Some("v"));
    let pg = compile(builder, false);
    assert!(
        pg.statement.contains(
            "WHEN pg_typeof((\"p\".\"age_str\")) IN ('real'::regtype, 'double precision'::regtype) THEN"
        ),
        "{}",
        pg.statement
    );
    assert!(
        pg.statement
            .contains("CAST('9223372036854775808' AS double precision)"),
        "{}",
        pg.statement
    );
    assert!(
        pg.statement
            .contains("WHEN pg_typeof((\"p\".\"age_str\")) = 'numeric'::regtype THEN"),
        "{}",
        pg.statement
    );
    assert!(
        pg.statement
            .contains("ELSE '0' END AS NUMERIC) * 0 AS BIGINT)"),
        "{}",
        pg.statement
    );
    assert!(!pg.statement.contains("random()"), "{}", pg.statement);
    assert!(!pg.statement.contains("(SELECT"), "{}", pg.statement);

    let mut builder = QueryBuilder::new();
    let dec_val = builder.prop("p", "dec_val");
    let call = builder.function("toInteger", vec![dec_val]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .select_expr(call, Some("v"));
    let duck = compile(builder, true);
    assert!(
        duck.statement
            .contains("WHEN typeof(v) = 'VARCHAR' OR typeof(v) LIKE 'DECIMAL%'"),
        "{}",
        duck.statement
    );
    assert!(
        duck.statement.contains(
            "FROM (SELECT v, CAST(v AS VARCHAR) AS t, TRY_CAST(t AS DECIMAL(38,19)) AS d, TRY_CAST(v AS DOUBLE) AS dv, "
        ),
        "{}",
        duck.statement
    );
    assert!(!duck.statement.contains("LATERAL"), "{}", duck.statement);
    assert!(
        !duck.statement.contains("DECIMAL(38, 9)"),
        "{}",
        duck.statement
    );
    assert!(
        duck.statement.contains(
            "CASE WHEN typeof(v) LIKE 'DECIMAL%' THEN CASE WHEN left(t, 1) = '-' THEN CAST(-9223372036854775808 AS BIGINT)"
        ),
        "{}",
        duck.statement
    );

    let mut builder = QueryBuilder::new();
    let value = builder.param("v");
    let call = builder.function("toInteger", vec![value]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .select_expr(call, Some("v"));
    let pg_param = compile(builder, false);
    assert!(
        pg_param
            .statement
            .contains("ELSE '0' END AS NUMERIC) * 0 AS BIGINT)"),
        "{}",
        pg_param.statement
    );
    assert!(
        !pg_param.statement.contains("random()"),
        "{}",
        pg_param.statement
    );
    let mut builder = QueryBuilder::new();
    let value = builder.param("v");
    let call = builder.function("toInteger", vec![value]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .select_expr(call, Some("v"));
    let duck_param = compile(builder, true);
    assert!(
        duck_param
            .statement
            .contains("error('integer value out of range')"),
        "{}",
        duck_param.statement
    );
}

#[test]
fn sql_pgq_to_float_string_overflow_and_underflow() {
    fn compile_literal(value: &str, duck: bool) -> CompiledQuery {
        let mut builder = QueryBuilder::new();
        let literal = builder.literal(value);
        let call = builder.function("toFloat", vec![literal]);
        builder
            .match_node(Some("p"), vec!["Person"])
            .select_expr(call, Some("v"));
        compile(builder, duck)
    }

    for (value, expected) in [
        ("1e400", "CAST('Infinity' AS DOUBLE"),
        ("-1e400", "CAST('-Infinity' AS DOUBLE"),
        ("1e-400", "CAST('0.0' AS DOUBLE"),
        ("1e400000000000000000", "CAST('Infinity' AS DOUBLE"),
        ("1e-400000000000000000", "CAST('0.0' AS DOUBLE"),
    ] {
        for duck in [false, true] {
            let compiled = compile_literal(value, duck);
            assert!(
                compiled.statement.contains(expected),
                "{value} duck={duck}: {}",
                compiled.statement
            );
        }
    }

    for duck in [false, true] {
        let mut builder = QueryBuilder::new();
        let value = builder.param("v");
        let call = builder.function("toFloat", vec![value]);
        builder
            .match_node(Some("p"), vec!["Person"])
            .select_expr(call, Some("v"));
        let compiled = compile(builder, duck);
        if duck {
            assert!(
                compiled.statement.contains("TRY_CAST") && compiled.statement.contains("DOUBLE"),
                "{}",
                compiled.statement
            );
            assert!(
                compiled.statement.contains("NaN|[+-]?Infinity"),
                "{}",
                compiled.statement
            );
        } else {
            assert!(
                compiled
                    .statement
                    .contains("1.797693134862315807937289714053e308"),
                "{}",
                compiled.statement
            );
            assert!(
                compiled
                    .statement
                    .contains("2.470328229206232720882843964341e-324"),
                "{}",
                compiled.statement
            );
            assert!(
                compiled.statement.contains("btrim"),
                "{}",
                compiled.statement
            );
        }
    }
}

#[test]
fn sql_pgq_duckpgq_rejects_zero_and_multi_hop_quantifiers() {
    fn compile_hops(min_hops: u32, max_hops: u32) -> voyager_ogm::Result<CompiledQuery> {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .hops(min_hops, max_hops)
            .node(Some("b"), vec!["Person"])
            .field("b", "name", Some("b_name"));
        let (arena, root) = builder.build();
        SqlPgqEmitter::new("g")
            .for_duckpgq()
            .visit_query(&arena, root)
    }

    let zero = compile_hops(0, 1).unwrap_err();
    assert_eq!(zero.code(), ErrorCode::UnsupportedFeature);
    assert!(
        zero.to_string()
            .contains("Zero-hop variable-length path quantifier"),
        "{zero}"
    );

    let multi = compile_hops(1, 2).unwrap_err();
    assert_eq!(multi.code(), ErrorCode::UnsupportedFeature);
    assert!(
        multi
            .to_string()
            .contains("Multi-hop variable-length path quantifier"),
        "{multi}"
    );

    let fixed_multi = compile_hops(2, 2).unwrap_err();
    assert_eq!(fixed_multi.code(), ErrorCode::UnsupportedFeature);
    assert!(
        fixed_multi
            .to_string()
            .contains("Multi-hop variable-length path quantifier ('{2,2}')"),
        "{fixed_multi}"
    );

    let single = compile_hops(1, 1).unwrap();
    assert!(
        single.statement.contains("]->{1,1} "),
        "{}",
        single.statement
    );
}

#[test]
fn sql_pgq_left_right_cast_the_length_to_integer_on_postgres() {
    let mut builder = QueryBuilder::new();
    let name = builder.prop("p", "name");
    let one = builder.literal(1i64);
    let left = builder.function("left", vec![name, one]);
    let one = builder.literal(1i64);
    let right = builder.function("right", vec![name, one]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .select_expr(left, Some("lf"))
        .select_expr(right, Some("rt"));
    let pg = compile(builder, false);
    assert!(
        pg.statement.contains(
            "LEFT(\"p\".\"name\", CAST($__v0 AS INTEGER)) AS \"lf\", RIGHT(\"p\".\"name\", CAST($__v1 AS INTEGER)) AS \"rt\""
        ),
        "{}",
        pg.statement
    );

    let mut builder = QueryBuilder::new();
    let name = builder.prop("p", "name");
    let one = builder.literal(1i64);
    let left = builder.function("left", vec![name, one]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .select_expr(left, Some("lf"));
    let duck = compile(builder, true);
    assert!(
        duck.statement
            .contains("LEFT(\"p\".\"name\", $__v0) AS \"lf\""),
        "{}",
        duck.statement
    );

    let mut builder = QueryBuilder::new();
    let name = builder.prop("p", "name");
    let left = builder.function("left", vec![name]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .select_expr(left, Some("lf"));
    let (arena, root) = builder.build();
    let err = SqlPgqEmitter::new("g")
        .visit_query(&arena, root)
        .unwrap_err();
    assert!(err.to_string().contains("expects 2 arguments"), "{err}");
}

#[test]
fn sql_pgq_size_uses_cardinality_for_list_literals_and_dispatches_arrays() {
    let mut builder = QueryBuilder::new();
    let tags = builder.prop("p", "tags");
    let literal_one = builder.literal(1i64);
    let literal_two = builder.literal(2i64);
    let list = builder.list_literal(vec![literal_one, literal_two]);
    let size_list = builder.function("size", vec![tags]);
    let size_literal_list = builder.function("size", vec![list]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .select_expr(size_list, Some("tags_size"))
        .select_expr(size_literal_list, Some("literal_size"));
    let pg = compile(builder, false);
    assert!(
        pg.statement.contains(
            "CASE WHEN (\"p\".\"tags\") IS NULL THEN CAST(NULL AS BIGINT) WHEN jsonb_typeof(to_jsonb((\"p\".\"tags\"))) = 'array' THEN CAST(jsonb_array_length("
        ),
        "{}",
        pg.statement
    );
    assert!(
        pg.statement.contains("CARDINALITY(ARRAY["),
        "{}",
        pg.statement
    );

    let mut builder = QueryBuilder::new();
    let list = builder.literal(LiteralValue::List(vec![
        LiteralValue::Int64(1),
        LiteralValue::Int64(2),
    ]));
    let size_literal_list = builder.function("size", vec![list]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .select_expr(size_literal_list, Some("literal_size"));
    let pg_literal = compile(builder, false);
    assert!(
        pg_literal
            .statement
            .contains("CAST(2 AS BIGINT) AS \"literal_size\""),
        "{}",
        pg_literal.statement
    );
    assert!(
        pg_literal.parameters.is_empty(),
        "{:?}",
        pg_literal.parameters
    );

    let mut builder = QueryBuilder::new();
    let list = builder.literal(LiteralValue::List(vec![]));
    let size_literal_list = builder.function("size", vec![list]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .select_expr(size_literal_list, Some("literal_size"));
    let pg_empty = compile(builder, false);
    assert!(
        pg_empty
            .statement
            .contains("CAST(0 AS BIGINT) AS \"literal_size\""),
        "{}",
        pg_empty.statement
    );

    let mut builder = QueryBuilder::new();
    let tags = builder.prop("p", "tags");
    let size_list = builder.function("size", vec![tags]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .select_expr(size_list, Some("tags_size"));
    let duck = compile(builder, true);
    assert!(
        duck.statement
            .contains("WHEN json_type(to_json((\"p\".\"tags\"))) = 'ARRAY'"),
        "{}",
        duck.statement
    );
    assert!(
        duck.statement
            .contains("LENGTH(CAST((\"p\".\"tags\") AS VARCHAR))"),
        "{}",
        duck.statement
    );
}

#[test]
fn sql_pgq_compiled_columns_follow_disambiguated_output_names() {
    for duck in [false, true] {
        let mut builder = QueryBuilder::new();
        builder
            .match_node(Some("a"), vec!["Person"])
            .to(vec!["KNOWS"], Some("r"))
            .node(Some("b"), vec!["Person"])
            .field("a", "name", None::<String>)
            .field("b", "name", None::<String>);
        let compiled = compile(builder, duck);
        assert_eq!(
            compiled
                .columns
                .iter()
                .map(|column| (column.name.as_str(), column.alias.as_deref()))
                .collect::<Vec<_>>(),
            vec![("name", None), ("name_1", None)],
            "{duck}: {}",
            compiled.statement
        );
    }

    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("r"))
        .node(Some("b"), vec!["Person"])
        .field("a", "name", Some("x"))
        .field("b", "name", Some("x"));
    let compiled = compile(builder, false);
    assert_eq!(
        compiled
            .columns
            .iter()
            .map(|column| (column.name.as_str(), column.alias.as_deref()))
            .collect::<Vec<_>>(),
        vec![("x", Some("x")), ("x_1", Some("x_1"))]
    );
}

#[test]
fn sql_pgq_two_arg_round_casts_result_to_double_precision() {
    let mut builder = QueryBuilder::new();
    let score = builder.prop("p", "score");
    let precision = builder.literal(1i64);
    let round = builder.function("round", vec![score, precision]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .select_expr(round, Some("r"));
    let pg = compile(builder, false);
    assert!(
        pg.statement.contains(
            "CAST(ROUND(CAST(\"p\".\"score\" AS NUMERIC), CAST($__v0 AS INTEGER)) AS DOUBLE PRECISION) AS \"r\""
        ),
        "{}",
        pg.statement
    );
}

#[test]
fn sql_pgq_unaliased_complex_projections_get_explicit_aliases() {
    for duck in [false, true] {
        let mut builder = QueryBuilder::new();
        builder.match_node(Some("p"), vec!["Person"]);
        builder.r#return();
        let age = builder.prop("p", "age");
        let one = builder.literal(1i64);
        let greater = builder.binary_expr(age, BinaryOp::Gt, one);
        builder.select_expr(greater, None::<String>);
        let age = builder.prop("p", "age");
        let hundred = builder.literal(100i64);
        let less = builder.binary_expr(age, BinaryOp::Lt, hundred);
        builder.select_expr(less, None::<String>);
        let compiled = compile(builder, duck);
        assert_eq!(
            compiled
                .columns
                .iter()
                .map(|column| (column.name.as_str(), column.alias.as_deref()))
                .collect::<Vec<_>>(),
            vec![("col", None), ("col_1", None)],
            "{duck}: {}",
            compiled.statement
        );
        assert!(
            compiled.statement.contains("AS \"col\"")
                && compiled.statement.contains("AS \"col_1\""),
            "{duck}: {}",
            compiled.statement
        );
    }

    let mut builder = QueryBuilder::new();
    builder
        .match_node(Some("a"), vec!["Person"])
        .to(vec!["KNOWS"], Some("r1"))
        .node(Some("b"), vec!["Person"])
        .to(vec!["KNOWS"], Some("r2"))
        .node(Some("c"), vec!["Person"]);
    builder.r#return();
    builder.field("a", "name", None::<String>);
    builder.field("b", "name", None::<String>);
    builder.field("c", "name", Some("name_1"));
    let compiled = compile(builder, false);
    assert_eq!(
        compiled
            .columns
            .iter()
            .map(|column| (column.name.as_str(), column.alias.as_deref()))
            .collect::<Vec<_>>(),
        vec![
            ("name", None),
            ("name_1", None),
            ("name_1_1", Some("name_1_1"))
        ],
        "{}",
        compiled.statement
    );
    assert!(compiled.statement.contains("AS \"name_1\""));
    assert!(compiled.statement.contains("AS \"name_1_1\""));
}

#[test]
fn sql_pgq_runtime_parameters_use_typed_array_wrappers_without_subqueries() {
    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let xs = builder.param("xs");
    let size = builder.function("size", vec![xs]);
    builder.select_expr(size, Some("v"));
    let pg = compile(builder, false);
    assert!(
        pg.statement.contains("array_ndims(ARRAY[$xs]) > 1")
            && pg.statement.contains("array_length(ARRAY[$xs], 2)")
            && pg.statement.contains("pg_input_is_valid(")
            && pg.statement.contains("jsonb_array_length("),
        "{}",
        pg.statement
    );
    assert!(
        !pg.statement.contains("cardinality(ARRAY[$xs])"),
        "{}",
        pg.statement
    );
    assert!(!pg.statement.contains("(SELECT"), "{}", pg.statement);

    let mut builder = QueryBuilder::new();
    builder.match_node(Some("p"), vec!["Person"]);
    let xs = builder.param("xs");
    let size = builder.function("size", vec![xs]);
    builder.select_expr(size, Some("v"));
    let duck = compile(builder, true);
    assert!(
        duck.statement
            .contains("json_type(to_json(($xs))) = 'ARRAY'"),
        "{}",
        duck.statement
    );
}

#[test]
fn sql_pgq_size_refuses_map_literal_and_rejects_negative_lengths_and_precision() {
    for duck in [false, true] {
        let mut builder = QueryBuilder::new();
        builder.match_node(Some("p"), vec!["Person"]);
        let map = builder.literal(LiteralValue::Map(vec![(
            "a".to_string(),
            LiteralValue::Int64(1),
        )]));
        let size = builder.function("size", vec![map]);
        builder.select_expr(size, Some("v"));
        let (arena, root) = builder.build();
        let mut emitter = if duck {
            SqlPgqEmitter::new("g").for_duckpgq()
        } else {
            SqlPgqEmitter::new("g")
        };
        let err = emitter.visit_query(&arena, root).unwrap_err();
        assert_eq!(err.code(), ErrorCode::EmissionError);
        assert!(err.to_string().contains("Function 'size'"), "{err}");
    }

    for (function, arg_is_precision) in [("left", false), ("right", false), ("round", true)] {
        for duck in [false, true] {
            let mut builder = QueryBuilder::new();
            builder.match_node(Some("p"), vec!["Person"]);
            let name = builder.prop("p", "name");
            let value = if arg_is_precision {
                builder.prop("p", "score")
            } else {
                name
            };
            let negative = builder.literal(-1i64);
            let call = builder.function(function, vec![value, negative]);
            builder.select_expr(call, Some("v"));
            let (arena, root) = builder.build();
            let mut emitter = if duck {
                SqlPgqEmitter::new("g").for_duckpgq()
            } else {
                SqlPgqEmitter::new("g")
            };
            let err = emitter.visit_query(&arena, root).unwrap_err();
            assert_eq!(err.code(), ErrorCode::EmissionError, "{function}: {err}");
            assert!(
                err.to_string().contains("cannot be negative"),
                "{function}: {err}"
            );
        }
    }
}

#[test]
fn sql_pgq_dynamic_negative_length_and_precision_guards_are_emitted() {
    for (function, expected_pg, expected_duck) in [
        ("left", "/ 0", "error('negative length')"),
        ("right", "/ 0", "error('negative length')"),
        ("round", "/ 0", "error('negative precision')"),
    ] {
        for duck in [false, true] {
            let mut builder = QueryBuilder::new();
            builder.match_node(Some("p"), vec!["Person"]);
            let value = if function == "round" {
                builder.prop("p", "score")
            } else {
                builder.prop("p", "name")
            };
            let amount = builder.param("n");
            let call = builder.function(function, vec![value, amount]);
            builder.select_expr(call, Some("v"));
            let compiled = compile(builder, duck);
            let expected = if duck { expected_duck } else { expected_pg };
            assert!(
                compiled.statement.contains(expected),
                "{function} duck={duck}: {}",
                compiled.statement
            );
        }
    }
}

#[test]
fn sql_pgq_text_conversions_use_compact_lowering_with_documented_limits() {
    let mut builder = QueryBuilder::new();
    let value = builder.param("v");
    let call = builder.function("toInteger", vec![value]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .select_expr(call, Some("v"));
    let pg_int = compile(builder, false);
    assert!(
        pg_int
            .statement
            .contains("NOT BETWEEN -2147483647 AND 2147483648"),
        "{}",
        pg_int.statement
    );
    assert!(
        pg_int.statement.contains("pg_input_is_valid("),
        "{}",
        pg_int.statement
    );
    assert!(pg_int.statement.contains("TRUNC("), "{}", pg_int.statement);
    assert!(
        pg_int
            .statement
            .contains("ELSE '0' END AS NUMERIC) * 0 AS BIGINT)"),
        "{}",
        pg_int.statement
    );
    assert!(
        !pg_int.statement.contains("random()"),
        "{}",
        pg_int.statement
    );
    assert!(
        !pg_int.statement.contains("rpad(left(ltrim("),
        "{}",
        pg_int.statement
    );

    let mut builder = QueryBuilder::new();
    let value = builder.param("v");
    let call = builder.function("toInteger", vec![value]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .select_expr(call, Some("v"));
    let duck_int = compile(builder, true);
    assert!(
        duck_int.statement.contains("DECIMAL(38,19)"),
        "{}",
        duck_int.statement
    );
    assert!(
        duck_int
            .statement
            .contains("NOT BETWEEN -2147483647 AND 2147483648"),
        "{}",
        duck_int.statement
    );
    assert!(
        duck_int
            .statement
            .contains("FROM (SELECT v, CAST(v AS VARCHAR) AS t"),
        "{}",
        duck_int.statement
    );
    assert!(
        !duck_int.statement.contains("LATERAL"),
        "{}",
        duck_int.statement
    );

    let mut builder = QueryBuilder::new();
    let value = builder.param("v");
    let call = builder.function("toFloat", vec![value]);
    builder
        .match_node(Some("p"), vec!["Person"])
        .select_expr(call, Some("v"));
    let pg_float = compile(builder, false);
    assert!(
        pg_float
            .statement
            .contains("COALESCE(CAST(CASE WHEN pg_input_is_valid("),
        "{}",
        pg_float.statement
    );
    assert!(
        pg_float
            .statement
            .contains("CAST('-0.0' AS DOUBLE PRECISION)"),
        "{}",
        pg_float.statement
    );
    assert!(
        !pg_float
            .statement
            .contains("'double precision') THEN CAST("),
        "{}",
        pg_float.statement
    );
    assert!(
        pg_float
            .statement
            .contains("btrim((CAST(((ARRAY[$v])[1]) AS TEXT)), E' \\t\\n\\r\\f\\v')"),
        "{}",
        pg_float.statement
    );
}
