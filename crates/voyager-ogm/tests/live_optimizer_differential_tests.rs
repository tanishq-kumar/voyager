#![cfg(feature = "serde")]
//! Live differential checks verifying `OptimizationLevel::None`, `Standard`,
//! and `Aggressive` produce identical rows on Neo4j 5.26 and embedded DuckPGQ.
//!
//! Every checked query is built with [`QueryBuilder`] and compiled by Voyager at
//! all three optimization levels; only the graph/table setup is written by hand.
//! Neo4j skips cleanly when port 7687 is unreachable unless
//! `VOYAGER_LIVE_REQUIRED=1` is set.

use std::collections::HashMap;
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;
use voyager_ogm::ast::{AggregationFunc, BinaryOp, LiteralValue};
use voyager_ogm::builder::QueryBuilder;
use voyager_ogm::compile::{CompileOptions, Dialect, compile};
use voyager_ogm::optimizer::OptimizationLevel;
use voyager_ogm::visitor::CompiledQuery;

const HOST: &str = "127.0.0.1";
const NEO4J_PORT: u16 = 7687;
const LABEL: &str = "ZzFix714RsPerson";
const REL: &str = "ZZ_FIX714_RS_KNOWS";
const DUCK_GRAPH: &str = "zz_fix714_rs_diff_g";

const PYTHON_RUNNER: &str = r#"
import json
import math
import sys
import time

payload = json.load(sys.stdin)
engine = payload["engine"]
started = time.monotonic()


def decode_param(v):
    if isinstance(v, dict) and v == {"__nan__": True}:
        return float("nan")
    if isinstance(v, list):
        return [decode_param(x) for x in v]
    if isinstance(v, dict):
        return {k: decode_param(val) for k, val in v.items()}
    return v


def encode_value(v):
    if v is None:
        return {"t": "null", "v": None}
    if isinstance(v, bool):
        return {"t": "bool", "v": v}
    if isinstance(v, int):
        return {"t": "int", "v": v}
    if isinstance(v, float):
        if math.isnan(v):
            return {"t": "float", "v": "NaN"}
        if v == 0.0 and math.copysign(1.0, v) < 0:
            return {"t": "float", "v": "-0.0"}
        return {"t": "float", "v": v}
    if isinstance(v, str):
        return {"t": "str", "v": v}
    if isinstance(v, list):
        return {"t": "list", "v": [encode_value(x) for x in v]}
    if isinstance(v, dict):
        return {"t": "dict", "v": {k: encode_value(val) for k, val in sorted(v.items())}}
    return {"t": type(v).__name__, "v": repr(v)}


def encode_rows(rows):
    return [{k: encode_value(v) for k, v in sorted(row.items())} for row in rows]


if engine == "neo4j":
    try:
        from neo4j import GraphDatabase
    except ImportError as exc:
        print(json.dumps({"skip": f"neo4j driver unavailable: {exc}"}))
        sys.exit(0)
    driver = GraphDatabase.driver(payload["uri"], auth=tuple(payload["auth"]))
    try:
        with driver.session() as session:
            for stmt in payload["cleanup"]:
                session.run(stmt).consume()
            for stmt in payload["setup"]:
                session.run(stmt).consume()
            compiled_runs = []
            for item in payload["runs"]:
                params = {k: decode_param(v) for k, v in item["parameters"].items()}
                rows = [dict(r) for r in session.run(item["statement"], params)]
                compiled_runs.append({"name": item["name"], "level": item["level"], "rows": encode_rows(rows)})
    finally:
        try:
            with driver.session() as session:
                for stmt in payload["cleanup"]:
                    session.run(stmt).consume()
        finally:
            driver.close()
    print(json.dumps({"ok": True, "runs": compiled_runs, "elapsed": time.monotonic() - started}))
elif engine == "duckpgq":
    try:
        import duckdb
    except ImportError as exc:
        print(json.dumps({"skip": f"duckdb driver unavailable: {exc}"}))
        sys.exit(0)
    conn = duckdb.connect(config={"allow_unsigned_extensions": "true"})
    try:
        try:
            conn.execute("LOAD 'duckpgq';")
        except Exception as exc:
            print(json.dumps({"skip": f"duckpgq extension unavailable: {exc}"}))
            sys.exit(0)
        try:
            conn.execute("SET active_grammar_extensions = ['duckpgq'];")
        except Exception:
            pass
        for stmt in payload["setup"]:
            conn.execute(stmt)
        compiled_runs = []
        for item in payload["runs"]:
            stmt = item["statement"]
            params = {k: decode_param(v) for k, v in item["parameters"].items()}
            # Replace $__vN placeholders with positional ? parameters in order of occurrence.
            import re
            ordered = []
            def repl(m):
                ordered.append(params[m.group(1)])
                return "?"
            sql = re.sub(r"\$(__v\d+)", repl, stmt)
            cur = conn.execute(sql, ordered)
            cols = [d[0] for d in (cur.description or [])]
            rows = [{cols[i]: row[i] for i in range(len(cols))} for row in cur.fetchall()]
            compiled_runs.append({"name": item["name"], "level": item["level"], "rows": encode_rows(rows)})
    finally:
        conn.close()
    print(json.dumps({"ok": True, "runs": compiled_runs, "elapsed": time.monotonic() - started}))
"#;

fn port_open(port: u16) -> bool {
    let address: SocketAddr = format!("{HOST}:{port}").parse().expect("socket address");
    TcpStream::connect_timeout(&address, Duration::from_millis(500)).is_ok()
}

fn python_path() -> Option<PathBuf> {
    if let Some(configured) = std::env::var_os("VOYAGER_LIVE_PYTHON") {
        let path = PathBuf::from(configured);
        return path.is_file().then_some(path);
    }
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../.venv/bin/python");
    path.is_file().then_some(path)
}

fn live_required() -> bool {
    std::env::var("VOYAGER_LIVE_REQUIRED").as_deref() == Ok("1")
}

fn literal_to_json(value: &LiteralValue) -> Value {
    match value {
        LiteralValue::Null => Value::Null,
        LiteralValue::Bool(v) => Value::Bool(*v),
        LiteralValue::Int64(v) => Value::Number((*v).into()),
        LiteralValue::Float64(v) if v.is_nan() => serde_json::json!({"__nan__": true}),
        LiteralValue::Float64(v) => {
            serde_json::Number::from_f64(*v).map_or(Value::Null, Value::Number)
        }
        LiteralValue::String(v) => Value::String(v.clone()),
        LiteralValue::ParameterRef(v) => Value::String(v.clone()),
        LiteralValue::List(items) => Value::Array(items.iter().map(literal_to_json).collect()),
        LiteralValue::Map(entries) => Value::Object(
            entries
                .iter()
                .map(|(k, v)| (k.clone(), literal_to_json(v)))
                .collect(),
        ),
        LiteralValue::Date(v)
        | LiteralValue::DateTime(v)
        | LiteralValue::LocalDateTime(v)
        | LiteralValue::Time(v)
        | LiteralValue::LocalTime(v)
        | LiteralValue::Duration(v) => Value::String(v.clone()),
        LiteralValue::Point2D { srid, x, y } => {
            serde_json::json!({"srid": srid, "x": x, "y": y})
        }
        LiteralValue::Point3D { srid, x, y, z } => {
            serde_json::json!({"srid": srid, "x": x, "y": y, "z": z})
        }
        _ => Value::Null,
    }
}

fn params_to_json(params: &HashMap<String, LiteralValue>) -> Value {
    Value::Object(
        params
            .iter()
            .map(|(k, v)| (k.clone(), literal_to_json(v)))
            .collect(),
    )
}

fn sorted_rows(value: &Value) -> Vec<Value> {
    let mut rows = value.as_array().cloned().unwrap_or_default();
    rows.sort_by_key(|row| serde_json::to_string(row).unwrap_or_default());
    rows
}

fn level_label(level: OptimizationLevel) -> &'static str {
    match level {
        OptimizationLevel::None => "none",
        OptimizationLevel::Standard => "standard",
        OptimizationLevel::Aggressive => "aggressive",
    }
}

struct QueryCase {
    name: &'static str,
    build: fn() -> QueryBuilder,
}

fn compile_all_levels(
    cases: &[QueryCase],
    dialect: Dialect,
    graph_name: Option<&str>,
) -> Vec<(String, String, CompiledQuery)> {
    let mut out = Vec::new();
    for case in cases {
        for level in [
            OptimizationLevel::None,
            OptimizationLevel::Standard,
            OptimizationLevel::Aggressive,
        ] {
            let mut options = CompileOptions::new().with_optimization_level(level);
            if let Some(graph) = graph_name {
                options = options.with_graph_name(graph);
            }
            let compiled = compile((case.build)(), dialect.clone(), &options)
                .unwrap_or_else(|e| panic!("{} ({:?}) failed to compile: {e}", case.name, level));
            out.push((
                case.name.to_string(),
                level_label(level).to_string(),
                compiled,
            ));
        }
    }
    out
}

fn assert_optimizer_levels_agree(
    engine: &str,
    dialect: Dialect,
    graph_name: Option<&str>,
    setup: &[&str],
    cleanup: &[&str],
    cases: &[QueryCase],
) {
    let Some(python) = python_path() else {
        if live_required() {
            panic!("workspace .venv/bin/python missing");
        }
        println!("[SKIP] {engine}: workspace .venv/bin/python missing");
        return;
    };

    let compiled = compile_all_levels(cases, dialect, graph_name);
    let runs: Vec<Value> = compiled
        .iter()
        .map(|(name, level, cq)| {
            serde_json::json!({
                "name": name,
                "level": level,
                "statement": cq.statement,
                "parameters": params_to_json(&cq.parameters),
            })
        })
        .collect();

    let request = serde_json::json!({
        "engine": engine,
        "uri": format!("bolt://{HOST}:{NEO4J_PORT}"),
        "auth": ["neo4j", "voyagerpass123"],
        "setup": setup,
        "cleanup": cleanup,
        "runs": runs,
    });

    let started = Instant::now();
    let mut child = Command::new(python)
        .arg("-c")
        .arg(PYTHON_RUNNER)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn python");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&request).unwrap())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{engine} runner failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let payload: Value = serde_json::from_slice(&output.stdout).expect("runner json");
    if let Some(reason) = payload["skip"].as_str() {
        if live_required() {
            panic!("{engine} skipped under VOYAGER_LIVE_REQUIRED=1: {reason}");
        }
        println!("[SKIP] {engine}: {reason}");
        return;
    }

    let elapsed = started.elapsed();
    if engine == "neo4j" {
        assert!(
            elapsed > Duration::from_millis(5),
            "neo4j live round trip finished suspiciously fast: {elapsed:?}"
        );
    }
    assert_eq!(payload["ok"], Value::Bool(true), "{payload}");
    let run_results = payload["runs"].as_array().expect("runs array");
    let mut by_name: HashMap<String, Vec<(String, Vec<Value>)>> = HashMap::new();
    for entry in run_results {
        let name = entry["name"].as_str().unwrap().to_string();
        let level = entry["level"].as_str().unwrap().to_string();
        let rows = sorted_rows(&entry["rows"]);
        by_name.entry(name).or_default().push((level, rows));
    }

    for case in cases {
        let entries = by_name.get(case.name).expect("case results");
        let (base_level, base_rows) = &entries[0];
        for (level, rows) in &entries[1..] {
            assert_eq!(
                rows, base_rows,
                "{engine} query `{}` diverged between {base_level} and {level}",
                case.name
            );
        }
    }
    println!(
        "[PASS] {engine}: {} queries x 3 optimization levels verified in {:.3}s",
        cases.len(),
        elapsed.as_secs_f64()
    );
}

fn q_f1_case_when_true() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("p"), vec![LABEL]);
    let p_id = b.prop("p", "id");
    b.custom_expr(p_id, Some("id"));
    let p_age = b.prop("p", "age");
    let c30 = b.literal(30i64);
    let gt30 = b.binary_expr(p_age, BinaryOp::Gt, c30);
    let senior = b.literal("senior");
    let truth = b.literal(true);
    let other = b.literal("other");
    let case_expr = b.case_when(None, vec![(gt30, senior), (truth, other)], None);
    b.custom_expr(case_expr, Some("tier"));
    b.order_by_asc("p", "id");
    b
}

fn q_f1_case_when_one_eq_one() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("p"), vec![LABEL]);
    let p_id = b.prop("p", "id");
    b.custom_expr(p_id, Some("id"));
    let falsy = b.literal(false);
    let dead = b.literal("dead");
    let p_age = b.prop("p", "age");
    let c30 = b.literal(30i64);
    let gt30 = b.binary_expr(p_age, BinaryOp::Gt, c30);
    let senior = b.literal("senior");
    let one_a = b.literal(1i64);
    let one_b = b.literal(1i64);
    let one_eq_one = b.binary_expr(one_a, BinaryOp::Eq, one_b);
    let other = b.literal("other");
    let p_age_2 = b.prop("p", "age");
    let c28 = b.literal(28i64);
    let lt28 = b.binary_expr(p_age_2, BinaryOp::Lt, c28);
    let young = b.literal("young");
    let fallback = b.literal("fallback");
    let case_expr = b.case_when(
        None,
        vec![
            (falsy, dead),
            (gt30, senior),
            (one_eq_one, other),
            (lt28, young),
        ],
        Some(fallback),
    );
    b.custom_expr(case_expr, Some("tier"));
    b.order_by_asc("p", "id");
    b
}

fn q_f2_self_loop_underscore() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("_a"), vec![LABEL])
        .to(vec![REL], None::<&str>)
        .node(Some("_a"), Vec::<&str>::new());
    let one = b.literal(1i64);
    b.custom_expr(one, Some("ok"));
    b
}

fn q_f2_join_underscore() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("_a"), vec![LABEL])
        .pattern()
        .node(Some("_a"), Vec::<&str>::new())
        .to(vec![REL], None::<&str>)
        .node(Some("b"), vec![LABEL])
        .field("b", "id", Some("id"))
        .order_by_asc("b", "id");
    b
}

fn q_f2_single_unused_underscore() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("_unused"), vec![LABEL])
        .to(vec![REL], None::<&str>)
        .node(Some("b"), vec![LABEL])
        .field("b", "id", Some("id"))
        .order_by_asc("b", "id");
    b
}

fn q_f5_name_plus_zero() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("p"), vec![LABEL])
        .where_eq("p", "id", 1i64);
    let p_name = b.prop("p", "name");
    let zero = b.literal(0i64);
    let expr = b.binary_expr(p_name, BinaryOp::Add, zero);
    b.custom_expr(expr, Some("s"));
    b
}

fn q_f5_val_div_one() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("p"), vec![LABEL])
        .where_eq("p", "id", 1i64);
    let p_val = b.prop("p", "val");
    let one = b.literal(1i64);
    let expr = b.binary_expr(p_val, BinaryOp::Div, one);
    b.custom_expr(expr, Some("v"));
    b
}

fn q_f5_literal_int_div() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("p"), vec![LABEL])
        .where_eq("p", "id", 1i64);
    let c10 = b.literal(10i64);
    let c3 = b.literal(3i64);
    let d1 = b.binary_expr(c10, BinaryOp::Div, c3);
    b.custom_expr(d1, Some("d1"));
    let c7 = b.literal(7i64);
    let c2 = b.literal(2i64);
    let d2 = b.binary_expr(c7, BinaryOp::Div, c2);
    b.custom_expr(d2, Some("d2"));
    let c10_b = b.literal(10i64);
    let c2_b = b.literal(2i64);
    let d3 = b.binary_expr(c10_b, BinaryOp::Div, c2_b);
    b.custom_expr(d3, Some("d3"));
    b
}

fn q_f5_reassoc_string_plus() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("p"), vec![LABEL])
        .where_eq("p", "id", 1i64);
    let p_name = b.prop("p", "name");
    let c10 = b.literal(10i64);
    let c20 = b.literal(20i64);
    let inner = b.binary_expr(p_name, BinaryOp::Add, c10);
    let outer = b.binary_expr(inner, BinaryOp::Add, c20);
    b.custom_expr(outer, Some("s"));
    b
}

fn q_f5_reassoc_float_rounding() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("p"), vec![LABEL])
        .where_eq("p", "id", 1i64);
    let p_flt = b.prop("p", "flt");
    let c1_a = b.literal(1i64);
    let c1_b = b.literal(1i64);
    let inner = b.binary_expr(p_flt, BinaryOp::Add, c1_a);
    let outer = b.binary_expr(inner, BinaryOp::Add, c1_b);
    b.custom_expr(outer, Some("f"));
    b
}

fn q_f2_with_alias_underscore() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("a"), vec![LABEL])
        .where_eq("a", "id", 1i64);
    let a_id = b.ident("a");
    b.r#with().custom_expr(a_id, Some("_a"));
    b.r#match()
        .node(Some("_a"), Vec::<&str>::new())
        .to(vec![REL], None::<&str>)
        .node(Some("b"), vec![LABEL])
        .field("b", "id", Some("id"))
        .order_by_asc("b", "id");
    b
}

fn q_f2_call_subquery_alias_underscore() -> QueryBuilder {
    let mut sub = QueryBuilder::new();
    sub.match_node(Some("x"), vec![LABEL])
        .where_eq("x", "id", 1i64);
    let x_id = sub.ident("x");
    sub.custom_expr(x_id, Some("_a"));

    let mut b = QueryBuilder::new();
    b.call_subquery(sub, vec![]);
    b.r#match()
        .node(Some("_a"), Vec::<&str>::new())
        .to(vec![REL], None::<&str>)
        .node(Some("b"), vec![LABEL])
        .field("b", "id", Some("id"))
        .order_by_asc("b", "id");
    b
}

fn q_f2_unwind_alias_underscore() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("a"), vec![LABEL])
        .where_eq("a", "id", 1i64);
    let a_id = b.ident("a");
    let xs = b.list_literal(vec![a_id]);
    b.unwind(xs, "_a");
    b.r#match()
        .node(Some("_a"), Vec::<&str>::new())
        .to(vec![REL], None::<&str>)
        .node(Some("b"), vec![LABEL])
        .field("b", "id", Some("id"))
        .order_by_asc("b", "id");
    b
}

fn q_f5_nan_comparisons() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("p"), vec![LABEL])
        .where_eq("p", "id", 1i64);
    let nan1 = b.literal(f64::NAN);
    let nan2 = b.literal(f64::NAN);
    let eq = b.binary_expr(nan1, BinaryOp::Eq, nan2);
    b.custom_expr(eq, Some("nan_eq"));
    let nan3 = b.literal(f64::NAN);
    let nan4 = b.literal(f64::NAN);
    let neq = b.binary_expr(nan3, BinaryOp::Neq, nan4);
    b.custom_expr(neq, Some("nan_neq"));
    let nan5 = b.literal(f64::NAN);
    let zero = b.literal(0.0f64);
    let gt = b.binary_expr(nan5, BinaryOp::Gt, zero);
    b.custom_expr(gt, Some("nan_gt"));
    let zero_i = b.literal(0i64);
    let nan6 = b.literal(f64::NAN);
    let lt = b.binary_expr(zero_i, BinaryOp::Lt, nan6);
    b.custom_expr(lt, Some("zero_lt_nan"));
    b
}

fn q_f5_signed_zero_identity() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("p"), vec![LABEL])
        .where_eq("p", "id", 1i64);

    let big = b.literal(-9007199254740993i64);
    let fz = b.literal(0.0f64);
    let z = b.binary_expr(big, BinaryOp::Mul, fz);
    let iz = b.literal(0i64);
    let z_p0 = b.binary_expr(z, BinaryOp::Add, iz);
    b.custom_expr(z_p0, Some("v_p0"));

    let iz_l = b.literal(0i64);
    let big_l = b.literal(-9007199254740993i64);
    let fz_l = b.literal(0.0f64);
    let z_l = b.binary_expr(big_l, BinaryOp::Mul, fz_l);
    let z_0p = b.binary_expr(iz_l, BinaryOp::Add, z_l);
    b.custom_expr(z_0p, Some("v_0p"));

    let negz = b.literal(-0.0f64);
    let big_r = b.literal(9007199254740993i64);
    let raw = b.binary_expr(negz, BinaryOp::Mul, big_r);
    b.custom_expr(raw, Some("raw_negzero"));

    let negz2 = b.literal(-0.0f64);
    let big_r2 = b.literal(9007199254740993i64);
    let raw2 = b.binary_expr(negz2, BinaryOp::Mul, big_r2);
    let iz2 = b.literal(0i64);
    let nz_p0 = b.binary_expr(raw2, BinaryOp::Add, iz2);
    b.custom_expr(nz_p0, Some("negzero_p0"));
    b
}

fn q_f5_signed_zero_ordered_comparisons() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("p"), vec![LABEL])
        .where_eq("p", "id", 1i64);

    macro_rules! cmp_col {
        ($name:expr, $left:expr, $op:expr, $right:expr) => {{
            let l = b.literal($left);
            let r = b.literal($right);
            let e = b.binary_expr(l, $op, r);
            b.custom_expr(e, Some($name));
        }};
    }
    cmp_col!("lt", -0.0f64, BinaryOp::Lt, 0.0f64);
    cmp_col!("lte", -0.0f64, BinaryOp::Lte, 0.0f64);
    cmp_col!("gt", -0.0f64, BinaryOp::Gt, 0.0f64);
    cmp_col!("gte", -0.0f64, BinaryOp::Gte, 0.0f64);
    cmp_col!("eq", -0.0f64, BinaryOp::Eq, 0.0f64);
    cmp_col!("neq", -0.0f64, BinaryOp::Neq, 0.0f64);
    cmp_col!("lt2", 0.0f64, BinaryOp::Lt, -0.0f64);
    cmp_col!("lte2", 0.0f64, BinaryOp::Lte, -0.0f64);
    cmp_col!("gt2", 0.0f64, BinaryOp::Gt, -0.0f64);
    cmp_col!("gte2", 0.0f64, BinaryOp::Gte, -0.0f64);
    b
}

fn q_f5_float_modulo() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("p"), vec![LABEL])
        .where_eq("p", "id", 1i64);
    let f1 = b.literal(-7.0f64);
    let f2 = b.literal(3.0f64);
    let fmod = b.binary_expr(f1, BinaryOp::Mod, f2);
    b.custom_expr(fmod, Some("fmod"));
    let i1 = b.literal(-7i64);
    let i2 = b.literal(3i64);
    let imod = b.binary_expr(i1, BinaryOp::Mod, i2);
    b.custom_expr(imod, Some("imod"));
    let i3 = b.literal(-7i64);
    let f4 = b.literal(3.0f64);
    let mixed = b.binary_expr(i3, BinaryOp::Mod, f4);
    b.custom_expr(mixed, Some("mixed_mod"));
    b
}

fn q_f5_float_mixed_division_types() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("p"), vec![LABEL])
        .where_eq("p", "id", 1i64);
    let i10 = b.literal(10i64);
    let f4 = b.literal(4.0f64);
    let mixed = b.binary_expr(i10, BinaryOp::Div, f4);
    b.custom_expr(mixed, Some("mixed_div"));
    let f10 = b.literal(10.0f64);
    let i1 = b.literal(1i64);
    let fdiv = b.binary_expr(f10, BinaryOp::Div, i1);
    b.custom_expr(fdiv, Some("float_div"));
    let p_flt = b.prop("p", "flt");
    let i1_b = b.literal(1i64);
    let prop_div = b.binary_expr(p_flt, BinaryOp::Div, i1_b);
    b.custom_expr(prop_div, Some("flt_div"));
    let negz = b.literal(-0.0f64);
    let big = b.literal(9007199254740993i64);
    let raw = b.binary_expr(negz, BinaryOp::Mul, big);
    b.custom_expr(raw, Some("negzero_raw"));
    let negz2 = b.literal(-0.0f64);
    let big2 = b.literal(9007199254740993i64);
    let raw2 = b.binary_expr(negz2, BinaryOp::Mul, big2);
    let iz = b.literal(0i64);
    let p0 = b.binary_expr(raw2, BinaryOp::Add, iz);
    b.custom_expr(p0, Some("negzero_p0"));
    b
}

fn q_ordinary_eq_pushdown() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("p"), vec![LABEL])
        .where_eq("p", "city", "NYC")
        .field("p", "id", Some("id"))
        .order_by_asc("p", "id");
    b
}

fn q_ordinary_aggregation() -> QueryBuilder {
    let mut b = QueryBuilder::new();
    b.match_node(Some("p"), vec![LABEL])
        .select_property_aggregate("p", "id", AggregationFunc::Count, Some("cnt"))
        .select_property_aggregate("p", "val", AggregationFunc::Sum, Some("total"));
    b
}

#[test]
fn live_neo4j_optimizer_differential() {
    if !port_open(NEO4J_PORT) {
        if live_required() {
            panic!("Neo4j 5.26 is required but unreachable on {HOST}:{NEO4J_PORT}");
        }
        println!("[SKIP] neo4j: not reachable on {HOST}:{NEO4J_PORT}");
        return;
    }

    let cleanup = [format!("MATCH (n:{LABEL}) DETACH DELETE n")];
    let setup = [format!(
        "CREATE (a:{LABEL} {{id: 1, name: 'Alice', age: 25, val: 10, flt: 1e16, city: 'NYC'}}), \
         (b:{LABEL} {{id: 2, name: 'Bob', age: 40, val: 20, flt: 2.5, city: 'LA'}}), \
         (c:{LABEL} {{id: 3, name: 'Carol', age: 30, val: 30, flt: 3.5, city: 'NYC'}}), \
         (a)-[:{REL}]->(b), (b)-[:{REL}]->(c)"
    )];
    let cleanup_refs: Vec<&str> = cleanup.iter().map(String::as_str).collect();
    let setup_refs: Vec<&str> = setup.iter().map(String::as_str).collect();

    let cases = [
        QueryCase {
            name: "f1_case_when_true",
            build: q_f1_case_when_true,
        },
        QueryCase {
            name: "f1_case_when_one_eq_one",
            build: q_f1_case_when_one_eq_one,
        },
        QueryCase {
            name: "f2_self_loop_underscore",
            build: q_f2_self_loop_underscore,
        },
        QueryCase {
            name: "f2_join_underscore",
            build: q_f2_join_underscore,
        },
        QueryCase {
            name: "f2_with_alias_underscore",
            build: q_f2_with_alias_underscore,
        },
        QueryCase {
            name: "f2_call_subquery_alias_underscore",
            build: q_f2_call_subquery_alias_underscore,
        },
        QueryCase {
            name: "f2_unwind_alias_underscore",
            build: q_f2_unwind_alias_underscore,
        },
        QueryCase {
            name: "f2_single_unused_underscore",
            build: q_f2_single_unused_underscore,
        },
        QueryCase {
            name: "f5_name_plus_zero",
            build: q_f5_name_plus_zero,
        },
        QueryCase {
            name: "f5_val_div_one",
            build: q_f5_val_div_one,
        },
        QueryCase {
            name: "f5_literal_int_div",
            build: q_f5_literal_int_div,
        },
        QueryCase {
            name: "f5_reassoc_string_plus",
            build: q_f5_reassoc_string_plus,
        },
        QueryCase {
            name: "f5_reassoc_float_rounding",
            build: q_f5_reassoc_float_rounding,
        },
        QueryCase {
            name: "f5_nan_comparisons",
            build: q_f5_nan_comparisons,
        },
        QueryCase {
            name: "f5_signed_zero_identity",
            build: q_f5_signed_zero_identity,
        },
        QueryCase {
            name: "f5_signed_zero_ordered_comparisons",
            build: q_f5_signed_zero_ordered_comparisons,
        },
        QueryCase {
            name: "f5_float_modulo",
            build: q_f5_float_modulo,
        },
        QueryCase {
            name: "f5_float_mixed_division_types",
            build: q_f5_float_mixed_division_types,
        },
        QueryCase {
            name: "ordinary_eq_pushdown",
            build: q_ordinary_eq_pushdown,
        },
        QueryCase {
            name: "ordinary_aggregation",
            build: q_ordinary_aggregation,
        },
    ];

    assert_optimizer_levels_agree(
        "neo4j",
        Dialect::Cypher,
        None,
        &setup_refs,
        &cleanup_refs,
        &cases,
    );
}

#[test]
fn live_duckpgq_optimizer_differential() {
    let setup = [
        "CREATE TABLE zz_fix714_rs_person (id INTEGER PRIMARY KEY, name VARCHAR, age INTEGER, val INTEGER, flt DOUBLE, city VARCHAR)".to_string(),
        "CREATE TABLE zz_fix714_rs_knows (id INTEGER PRIMARY KEY, src INTEGER, dst INTEGER)".to_string(),
        "INSERT INTO zz_fix714_rs_person VALUES (1, 'Alice', 25, 10, 1e16, 'NYC'), (2, 'Bob', 40, 20, 2.5, 'LA'), (3, 'Carol', 30, 30, 3.5, 'NYC')".to_string(),
        "INSERT INTO zz_fix714_rs_knows VALUES (1, 1, 2), (2, 2, 3)".to_string(),
        format!(
            "CREATE PROPERTY GRAPH {DUCK_GRAPH} VERTEX TABLES (zz_fix714_rs_person LABEL \"{LABEL}\") \
             EDGE TABLES (zz_fix714_rs_knows SOURCE KEY (src) REFERENCES zz_fix714_rs_person (id) \
             DESTINATION KEY (dst) REFERENCES zz_fix714_rs_person (id) LABEL \"{REL}\")"
        ),
    ];
    let setup_refs: Vec<&str> = setup.iter().map(String::as_str).collect();

    let cases = [
        QueryCase {
            name: "f1_case_when_true",
            build: q_f1_case_when_true,
        },
        QueryCase {
            name: "f1_case_when_one_eq_one",
            build: q_f1_case_when_one_eq_one,
        },
        QueryCase {
            name: "f2_self_loop_underscore",
            build: q_f2_self_loop_underscore,
        },
        QueryCase {
            name: "f2_single_unused_underscore",
            build: q_f2_single_unused_underscore,
        },
        QueryCase {
            name: "f5_val_div_one",
            build: q_f5_val_div_one,
        },
        QueryCase {
            name: "f5_literal_int_div",
            build: q_f5_literal_int_div,
        },
        QueryCase {
            name: "f5_reassoc_float_rounding",
            build: q_f5_reassoc_float_rounding,
        },
        QueryCase {
            name: "f5_nan_comparisons",
            build: q_f5_nan_comparisons,
        },
        QueryCase {
            name: "f5_signed_zero_identity",
            build: q_f5_signed_zero_identity,
        },
        QueryCase {
            name: "f5_signed_zero_ordered_comparisons",
            build: q_f5_signed_zero_ordered_comparisons,
        },
        QueryCase {
            name: "f5_float_modulo",
            build: q_f5_float_modulo,
        },
        QueryCase {
            name: "f5_float_mixed_division_types",
            build: q_f5_float_mixed_division_types,
        },
        QueryCase {
            name: "ordinary_eq_pushdown",
            build: q_ordinary_eq_pushdown,
        },
        QueryCase {
            name: "ordinary_aggregation",
            build: q_ordinary_aggregation,
        },
    ];

    assert_optimizer_levels_agree(
        "duckpgq",
        Dialect::DuckPgq,
        Some(DUCK_GRAPH),
        &setup_refs,
        &[],
        &cases,
    );
}
