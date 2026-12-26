"""Differential matrix for string extraction against origin/main behaviour.

Every changed string/list entry point is exercised with a valid string, None,
int, bytes, a list and a lone-surrogate string. Non-surrogate outcomes must
match the recorded origin/main results (same accept/reject, default, exception
type and message); a lone surrogate must raise VoyagerInputValueError with
code INVALID_INPUT.
"""

from __future__ import annotations

import json
import re
from pathlib import Path
from types import SimpleNamespace

import pytest
import voyager_ogm
import voyager_ogm._voyager_rs as native
from voyager_ogm import VoyagerInputValueError, fn, lit, map_
from voyager_ogm import expressions as ex
from voyager_ogm.models import BoundField, PredicateExpr

SURROGATE = "\ud800"


class StrSub(str):
    pass


class WeirdStr(str):
    def __str__(self) -> str:
        return "weird-override"


class HasStr:
    def __str__(self) -> str:
        return "has-str"


LEGACY_NON_SURROGATE_INPUTS = [
    ("valid_str", "v"),
    ("none", None),
    ("int", 7),
    ("bytes", b"v"),
    ("list", None),
]
EXTRA_NON_SURROGATE_INPUTS = [
    ("empty", ""),
    ("long", "z" * 4096),
    ("strsub", StrSub("v")),
    ("weirdstr", WeirdStr("v")),
    ("hasstr", HasStr()),
    ("nested_list", [["v"]]),
    ("nested_tuple", (("v",),)),
]
NON_SURROGATE_INPUTS = LEGACY_NON_SURROGATE_INPUTS + EXTRA_NON_SURROGATE_INPUTS


def _main_results() -> dict[str, dict[str, list[object]]]:
    path = Path(__file__).with_name("snapshots") / "string_extractor_main_parity.json"
    return json.loads(path.read_text(encoding="utf-8"))


def _short(value: object) -> object:
    if value is None or isinstance(value, (bool, int, float)):
        return value
    if isinstance(value, str):
        return value[:200]
    if isinstance(value, (list, tuple, dict)):
        normalized = re.sub(
            r"<[A-Za-z_][A-Za-z0-9_.]*\.([A-Za-z_][A-Za-z0-9_]*) object at 0x[0-9a-fA-F]+>",
            r"<\1 object>",
            str(value),
        )
        normalized = re.sub(r"0x[0-9a-fA-F]+", "0xADDR", normalized)
        return normalized[:200]
    return f"<{type(value).__name__}>"


def _outcome(fn_call, value: object) -> list[object]:
    try:
        result = fn_call(value)
    except BaseException as exc:
        message = str(exc)
        # Python 3.14 words unhashable dict keys as
        # "cannot use 'T' as a dict key (unhashable type: 'T')"; the snapshot
        # keeps the older "unhashable type: 'T'" wording.
        message = re.sub(
            r"^cannot use '[^']+' as a (?:dict key|set element) \((unhashable type: '[^']+')\)$",
            r"\1",
            message,
        )
        return ["err", type(exc).__name__, getattr(exc, "code", None), message]
    return ["ok", type(result).__name__, _short(result)]


def _build_cases() -> list[tuple[str, object, object]]:
    m = native
    cases: list[tuple[str, object, object]] = []

    def add(name: str, fn_call, list_value=None) -> None:
        cases.append((name, list_value, fn_call))

    # --- AstExpr ---
    for name, fn_call in {
        "AstExpr.prop_var": lambda v: m.AstExpr.prop(v, "p"),
        "AstExpr.prop_prop": lambda v: m.AstExpr.prop("n", v),
        "AstExpr.ident": lambda v: m.AstExpr.ident(v),
        "AstExpr.label_var": lambda v: m.AstExpr.label(v, ["L"]),
        "AstExpr.label_labels": lambda v: m.AstExpr.label("n", v),
        "AstExpr.lit_date": lambda v: m.AstExpr.lit_date(v),
        "AstExpr.lit_datetime": lambda v: m.AstExpr.lit_datetime(v),
        "AstExpr.lit_localdatetime": lambda v: m.AstExpr.lit_localdatetime(v),
        "AstExpr.lit_time": lambda v: m.AstExpr.lit_time(v),
        "AstExpr.lit_localtime": lambda v: m.AstExpr.lit_localtime(v),
        "AstExpr.lit_duration": lambda v: m.AstExpr.lit_duration(v),
        "AstExpr.binary_op": lambda v: m.AstExpr.binary(
            m.AstExpr.literal(1), v, m.AstExpr.literal(2)
        ),
        "AstExpr.unary_op": lambda v: m.AstExpr.unary(v, m.AstExpr.literal(1)),
        "AstExpr.function_name": lambda v: m.AstExpr.function(v, []),
        "AstExpr.literal_value": lambda v: m.AstExpr.literal(v),
        "AstExpr.literal_nested_list": lambda v: m.AstExpr.literal([v]),
        "AstExpr.literal_nested_dict_key": lambda v: m.AstExpr.literal({v: 1}),
        "AstExpr.literal_nested_dict_value": lambda v: m.AstExpr.literal({"k": v}),
    }.items():
        add(name, fn_call)

    # --- NativeQueryBuilder method parameters ---
    def qb_call(method: str, args: list[object]):
        builder = m.NativeQueryBuilder()
        if method == "import_match_patterns":
            args = [m.NativeQueryBuilder() if a is None else a for a in args]
        return getattr(builder, method)(*args)

    qb_specs = [
        ("is_variable_declared", "is_variable_declared", ["n"], [0]),
        ("find_variables_by_labels", "find_variables_by_labels", [["L"]], [0]),
        ("import_match_patterns_seen", "import_match_patterns", [None, ["n"]], [1]),
        ("node_var", "node", ["n", ["L"], None], [0]),
        ("node_labels", "node", ["n", ["L"], None], [1]),
        ("to_types", "to", [["T"], "r", None], [0]),
        ("to_var", "to", [["T"], "r", None], [1]),
        ("from_edge_types", "from_edge", [["T"], "r", None], [0]),
        ("from_edge_var", "from_edge", [["T"], "r", None], [1]),
        ("edge_types", "edge", [["T"], "r", None], [0]),
        ("edge_var", "edge", [["T"], "r", None], [1]),
        ("trail", "trail", ["p"], [0]),
        ("simple", "simple", ["p"], [0]),
        ("acyclic", "acyclic", ["p"], [0]),
        ("walk", "walk", ["p"], [0]),
        ("path_variable", "path_variable", ["p"], [0]),
        ("path_mode", "path_mode", ["trail"], [0]),
        ("select_expr_alias", "select_expr", [("lit", 1), "a"], [1]),
        ("custom_expr_alias", "custom_expr", [("lit", 1), "a"], [1]),
        ("where_property_var", "where_property", ["n", "p", "eq", 1], [0]),
        ("where_property_prop", "where_property", ["n", "p", "eq", 1], [1]),
        ("where_property_op", "where_property", ["n", "p", "eq", 1], [2]),
        ("where_eq_var", "where_eq", ["n", "p", 1], [0]),
        ("where_eq_prop", "where_eq", ["n", "p", 1], [1]),
        ("where_gt_var", "where_gt", ["n", "p", 1], [0]),
        ("where_gt_prop", "where_gt", ["n", "p", 1], [1]),
        ("where_gte_var", "where_gte", ["n", "p", 1], [0]),
        ("where_gte_prop", "where_gte", ["n", "p", 1], [1]),
        ("where_lt_var", "where_lt", ["n", "p", 1], [0]),
        ("where_lt_prop", "where_lt", ["n", "p", 1], [1]),
        ("where_lte_var", "where_lte", ["n", "p", 1], [0]),
        ("where_lte_prop", "where_lte", ["n", "p", 1], [1]),
        ("where_ne_var", "where_ne", ["n", "p", 1], [0]),
        ("where_ne_prop", "where_ne", ["n", "p", 1], [1]),
        ("where_in_var", "where_in", ["n", "p", 1], [0]),
        ("where_in_prop", "where_in", ["n", "p", 1], [1]),
        ("where_not_in_var", "where_not_in", ["n", "p", 1], [0]),
        ("where_not_in_prop", "where_not_in", ["n", "p", 1], [1]),
        ("where_contains_var", "where_contains", ["n", "p", "x"], [0]),
        ("where_contains_prop", "where_contains", ["n", "p", "x"], [1]),
        ("where_contains_val", "where_contains", ["n", "p", "x"], [2]),
        ("where_starts_with_var", "where_starts_with", ["n", "p", "x"], [0]),
        ("where_starts_with_prop", "where_starts_with", ["n", "p", "x"], [1]),
        ("where_starts_with_val", "where_starts_with", ["n", "p", "x"], [2]),
        ("where_ends_with_var", "where_ends_with", ["n", "p", "x"], [0]),
        ("where_ends_with_prop", "where_ends_with", ["n", "p", "x"], [1]),
        ("where_ends_with_val", "where_ends_with", ["n", "p", "x"], [2]),
        ("create_relationship_source", "create_relationship", ["a", "R", "b"], [0]),
        ("create_relationship_rel_type", "create_relationship", ["a", "R", "b"], [1]),
        ("create_relationship_target", "create_relationship", ["a", "R", "b"], [2]),
        ("create_relationship_direction", "create_relationship", ["a", "R", "b", "outgoing"], [3]),
        (
            "create_relationship_variable",
            "create_relationship",
            ["a", "R", "b", "outgoing", "r"],
            [4],
        ),
        ("merge_relationship_source", "merge_relationship", ["a", "R", "b"], [0]),
        ("merge_relationship_rel_type", "merge_relationship", ["a", "R", "b"], [1]),
        ("merge_relationship_target", "merge_relationship", ["a", "R", "b"], [2]),
        ("merge_relationship_direction", "merge_relationship", ["a", "R", "b", "outgoing"], [3]),
        (
            "merge_relationship_variable",
            "merge_relationship",
            ["a", "R", "b", "outgoing", "r"],
            [4],
        ),
        ("on_create_set_var", "on_create_set", ["n", "p", 1], [0]),
        ("on_create_set_prop", "on_create_set", ["n", "p", 1], [1]),
        ("on_match_set_var", "on_match_set", ["n", "p", 1], [0]),
        ("on_match_set_prop", "on_match_set", ["n", "p", 1], [1]),
        ("on_create_and_match_set_var", "on_create_and_match_set", ["n", "p", 1], [0]),
        ("on_create_and_match_set_prop", "on_create_and_match_set", ["n", "p", 1], [1]),
        ("fold_merge_eq_var", "fold_merge_eq", ["n", "p", 1], [0]),
        ("fold_merge_eq_prop", "fold_merge_eq", ["n", "p", 1], [1]),
        ("set_property_var", "set_property", ["n", "p", 1], [0]),
        ("set_property_prop", "set_property", ["n", "p", 1], [1]),
        ("set_merge_var", "set_merge", ["n", ("lit", 1)], [0]),
        ("delete", "delete", [["n"]], [0]),
        ("detach_delete", "detach_delete", [["n"]], [0]),
        ("unwind_param", "unwind", ["batch", "row"], [0]),
        ("unwind_alias", "unwind", ["batch", "row"], [1]),
        ("load_csv_url", "load_csv", ["file:///x.csv"], [0]),
        ("remove_property_var", "remove_property", ["n", "p"], [0]),
        ("remove_property_prop", "remove_property", ["n", "p"], [1]),
        ("field_var", "field", ["n", "p", "a"], [0]),
        ("field_prop", "field", ["n", "p", "a"], [1]),
        ("field_alias", "field", ["n", "p", "a"], [2]),
        ("aggregate_var", "aggregate", ["n", "p", "count", "a"], [0]),
        ("aggregate_prop", "aggregate", ["n", "p", "count", "a"], [1]),
        ("aggregate_func", "aggregate", ["n", "p", "count", "a"], [2]),
        ("aggregate_alias", "aggregate", ["n", "p", "count", "a"], [3]),
        ("aggregate_expr_func", "aggregate_expr", [("lit", 1), "count", "a"], [1]),
        ("aggregate_expr_alias", "aggregate_expr", [("lit", 1), "count", "a"], [2]),
        ("order_by_var", "order_by", ["n", "p", True], [0]),
        ("order_by_prop", "order_by", ["n", "p", True], [1]),
        ("limit_param", "limit_param", ["lim"], [0]),
        ("skip_param", "skip_param", ["sk"], [0]),
        ("offset_param", "offset_param", ["off"], [0]),
        ("let_var", "let_", ["x", ("lit", 1)], [0]),
        ("call_procedure_name", "call_procedure", ["db.labels"], [0]),
        ("yield_items", "yield_items", [["name"]], [0]),
        (
            "fulltext_dialect",
            "fulltext_search",
            ["cypher", False, "idx", "idx", "term", ["p"], "node", "score"],
            [0],
        ),
        (
            "fulltext_target",
            "fulltext_search",
            ["cypher", False, "idx", "idx", "term", ["p"], "node", "score"],
            [2],
        ),
        (
            "fulltext_falkordb_target",
            "fulltext_search",
            ["cypher", False, "idx", "idx", "term", ["p"], "node", "score"],
            [3],
        ),
        (
            "fulltext_query",
            "fulltext_search",
            ["cypher", False, "idx", "idx", "term", ["p"], "node", "score"],
            [4],
        ),
        (
            "fulltext_properties",
            "fulltext_search",
            ["cypher", False, "idx", "idx", "term", ["p"], "node", "score"],
            [5],
        ),
        (
            "fulltext_yield_node",
            "fulltext_search",
            ["cypher", False, "idx", "idx", "term", ["p"], "node", "score"],
            [6],
        ),
        (
            "fulltext_yield_score",
            "fulltext_search",
            ["cypher", False, "idx", "idx", "term", ["p"], "node", "score"],
            [7],
        ),
    ]
    for name, method, template, indices in qb_specs:
        for idx in indices:
            add(
                f"QB.{name}.p{idx}",
                lambda v, method=method, template=template, idx=idx: qb_call(
                    method, [*(template[:idx]), v, *(template[idx + 1 :])]
                ),
            )

    # Optional property lists
    props_bases = {
        "node_props": lambda v: m.NativeQueryBuilder().node("n", ["L"], v),
        "node_label_expr_props": lambda v: m.NativeQueryBuilder().node_label_expr(
            {"label": "L"}, "n", v
        ),
        "to_props": lambda v: m.NativeQueryBuilder().to(["T"], "r", v),
        "out_label_expr_props": lambda v: m.NativeQueryBuilder().out_label_expr(
            {"label": "R"}, "r", v
        ),
        "from_edge_props": lambda v: m.NativeQueryBuilder().from_edge(["T"], "r", v),
        "in_label_expr_props": lambda v: m.NativeQueryBuilder().in_label_expr(
            {"label": "R"}, "r", v
        ),
        "edge_props": lambda v: m.NativeQueryBuilder().edge(["T"], "r", v),
        "edge_label_expr_props": lambda v: m.NativeQueryBuilder().edge_label_expr(
            {"label": "R"}, "r", v
        ),
        "create_relationship_props": lambda v: m.NativeQueryBuilder().create_relationship(
            "a", "R", "b", properties=v
        ),
        "merge_relationship_props": lambda v: m.NativeQueryBuilder().merge_relationship(
            "a", "R", "b", properties=v
        ),
    }
    for name, fn_call in props_bases.items():
        add(f"QB.{name}", fn_call, list_value=[("p", 1)])
    for method in ("node_label_expr", "out_label_expr", "in_label_expr", "edge_label_expr"):
        add(
            f"QB.{method}_bad_expr_bad_props",
            lambda v, method=method: getattr(m.NativeQueryBuilder(), method)({"bogus": 1}, "n", v),
            list_value=[("p", 1)],
        )
    add(
        "QB.create_relationship_bad_direction_bad_props",
        lambda v: m.NativeQueryBuilder().create_relationship(
            "a", "R", "b", direction="bogus", properties=v
        ),
        list_value=[("p", 1)],
    )
    add(
        "QB.create_relationship_variable_bad_props",
        lambda v: m.NativeQueryBuilder().create_relationship(
            "a", "R", "b", variable=v, properties=7
        ),
    )
    add(
        "QB.merge_relationship_property_name",
        lambda v: m.NativeQueryBuilder().merge_relationship(
            "a", "R", "b", properties=([(v, 1)], [], [])
        ),
    )
    add(
        "QB.select_expr_alias_tuple",
        lambda v: m.NativeQueryBuilder().select_expr(("alias", ("lit", 1), v), "x"),
    )
    add(
        "QB.select_expr_agg_tuple_alias",
        lambda v: m.NativeQueryBuilder().select_expr(("agg", ("lit", 1), "count", v), "x"),
    )
    add(
        "QB.select_expr_agg_tuple_func",
        lambda v: m.NativeQueryBuilder().select_expr(("agg", ("lit", 1), v, "a"), "x"),
    )
    add(
        "QB.select_expr_tuple_tag",
        lambda v: m.NativeQueryBuilder().select_expr((v, ("lit", 1)), "x"),
    )
    add(
        "QB.custom_expr_alias_tuple",
        lambda v: m.NativeQueryBuilder().custom_expr(("alias", ("lit", 1), v), "x"),
    )

    # Relationship spec helpers
    def rel_spec(**extra):
        spec = {
            "source": "a",
            "source_labels": ["A"],
            "source_key": "id",
            "source_key_value": 1,
            "target": "b",
            "target_labels": ["B"],
            "target_key": "id",
            "target_key_value": 1,
            "direction": "outgoing",
            "rel_type": "R",
            "rel_variable": "r",
            "properties": [("p", 1)],
        }
        spec.update(extra)
        return spec

    rel_methods = {
        "navigate_relationship": [
            "source",
            "source_labels",
            "source_key",
            "source_key_value",
            "target",
            "target_labels",
            "target_key",
            "direction",
            "rel_type",
            "rel_variable",
        ],
        "connect_relationship": [
            "source",
            "source_labels",
            "source_key",
            "source_key_value",
            "target",
            "target_labels",
            "target_key",
            "target_key_value",
            "direction",
            "rel_type",
            "properties",
        ],
        "disconnect_relationship": [
            "source",
            "source_labels",
            "source_key",
            "source_key_value",
            "target",
            "target_labels",
            "target_key",
            "target_key_value",
            "direction",
            "rel_type",
            "rel_variable",
        ],
        "relationship_batch": [
            "source",
            "source_labels",
            "source_key",
            "source_key_value",
            "target",
            "target_labels",
            "target_key",
            "direction",
            "rel_type",
            "rel_variable",
            "properties",
            "batch_param",
            "row_alias",
        ],
    }
    for method, fields in rel_methods.items():
        for field in fields:
            add(
                f"QB.{method}.{field}",
                lambda v, method=method, field=field: getattr(m.NativeQueryBuilder(), method)(
                    rel_spec(**{field: v})
                ),
                list_value=[("p", 1)]
                if field == "properties"
                else (["L"] if "labels" in field else None),
            )

    # SelectInLoadSpec helpers
    def selectin_spec(**extra):
        spec = {
            "source_variable": "s",
            "source_labels": ["S"],
            "source_key": "id",
            "source_key_alias": "sid",
            "keys_param": "keys",
            "rel_type": "R",
            "direction": "outgoing",
            "rel_variable": "r",
            "target_variable": "t",
            "target_labels": ["T"],
            "target_columns": [("id", "tid")],
            "edge_columns": [("id", "eid")],
        }
        spec.update(extra)
        return spec

    for field in [
        "source_variable",
        "source_labels",
        "source_key",
        "source_key_alias",
        "keys_param",
        "rel_type",
        "direction",
        "rel_variable",
        "target_variable",
        "target_labels",
        "target_columns",
        "edge_columns",
        "target_element_id_alias",
        "target_labels_alias",
        "edge_element_id_alias",
    ]:
        list_value = (
            [("id", "tid")]
            if field == "target_columns"
            else (
                [("id", "eid")]
                if field == "edge_columns"
                else (["L"] if "labels" in field else None)
            )
        )
        add(
            f"QB.selectin_relationship.{field}",
            lambda v, field=field: m.NativeQueryBuilder().selectin_relationship(
                selectin_spec(**{field: v})
            ),
            list_value=list_value,
        )
    add(
        "QB.selectin_relationship.key",
        lambda v: m.NativeQueryBuilder().selectin_relationship(selectin_spec(**{v: "oops"})),
    )

    # Extra NativeQueryBuilder changed parameters
    def subquery_builder():
        builder = m.NativeQueryBuilder()
        builder.match()
        builder.node("n", ["N"], None)
        builder.return_()
        return builder

    for name, fn_call in {
        "QB.node_label_expr_variable": lambda v: m.NativeQueryBuilder().node_label_expr(
            {"label": "L"}, v, None
        ),
        "QB.out_label_expr_variable": lambda v: m.NativeQueryBuilder().out_label_expr(
            {"label": "R"}, v, None
        ),
        "QB.in_label_expr_variable": lambda v: m.NativeQueryBuilder().in_label_expr(
            {"label": "R"}, v, None
        ),
        "QB.edge_label_expr_variable": lambda v: m.NativeQueryBuilder().edge_label_expr(
            {"label": "R"}, v, None
        ),
        "QB.call_subquery_import_vars": lambda v: m.NativeQueryBuilder().call_subquery(
            subquery_builder(), v, False, None
        ),
        "QB.node_props_value": lambda v: m.NativeQueryBuilder().node("n", ["L"], [("p", v)]),
        "QB.merge_relationship_properties_value": lambda v: (
            m.NativeQueryBuilder().merge_relationship(
                "a", "R", "b", properties=([("p", v)], [], [])
            )
        ),
    }.items():
        add(name, fn_call)

    # Fluent tuple / spec expression handlers
    def sel(expr):
        return m.NativeQueryBuilder().select_expr(expr, "v")

    def node_step(var="n", labels=None, props=None):
        step = ["node", var, ["N"] if labels is None else labels]
        if props is not None:
            step.append(props)
        return step

    def pat(node_window=("n", ["N"], None), edge=None):
        steps = [node_step(*node_window)]
        if edge is not None:
            steps.append(
                ["edge", edge[0], edge[1], edge[2], None, None, edge[3] if len(edge) > 3 else None]
            )
            steps.append(node_step("m", ["M"]))
        return ("pattern_comp", steps, None, ("ident", "n"))

    for name, fn_call in {
        "QB.tuple.prop_var": lambda v: sel(("prop", v, "p")),
        "QB.tuple.prop_prop": lambda v: sel(("prop", "n", v)),
        "QB.tuple.ident": lambda v: sel(("ident", v)),
        "QB.tuple.param": lambda v: sel(("param", v)),
        "QB.tuple.lit_date": lambda v: sel(("lit_date", v)),
        "QB.tuple.lit_datetime": lambda v: sel(("lit_datetime", v)),
        "QB.tuple.lit_localdatetime": lambda v: sel(("lit_localdatetime", v)),
        "QB.tuple.lit_time": lambda v: sel(("lit_time", v)),
        "QB.tuple.lit_localtime": lambda v: sel(("lit_localtime", v)),
        "QB.tuple.lit_duration": lambda v: sel(("lit_duration", v)),
        "QB.tuple.fn_name": lambda v: sel(("fn", v, [])),
        "QB.tuple.bin_op": lambda v: sel(("bin", v, ("lit", 1), ("lit", 2))),
        "QB.tuple.unary_op": lambda v: sel(("unary", v, ("lit", 1))),
        "QB.tuple.alias_name": lambda v: sel(("alias", ("lit", 1), v)),
        "QB.tuple.list_comp_var": lambda v: sel(("list_comp", v, ("lit", [1]), None, None)),
        "QB.tuple.map_key": lambda v: sel(("map", [[v, ("lit", 1)]])),
        "QB.tuple.map_proj_tag": lambda v: sel(("map_proj", ("ident", "n"), [[v, "p"]])),
        "QB.tuple.map_proj_name": lambda v: sel(("map_proj", ("ident", "n"), [["prop", v]])),
        "QB.tuple.map_proj_key": lambda v: sel(
            ("map_proj", ("ident", "n"), [["entry", v, ("lit", 1)]])
        ),
        "QB.tuple.expr_tag": lambda v: sel((v,)),
        "QB.tuple.path_node_var": lambda v: sel(pat((v, ["N"], None))),
        "QB.tuple.path_node_labels": lambda v: sel(pat((None, v, None))),
        "QB.tuple.path_node_propkey": lambda v: sel(
            ("pattern_comp", [["node", "n", ["N"], {v: ("lit", 1)}]], None, ("ident", "n"))
        ),
        "QB.tuple.path_step_tag": lambda v: sel(
            ("pattern_comp", [[v, "n", ["N"]]], None, ("ident", "n"))
        ),
        "QB.tuple.path_edge_dir": lambda v: sel(pat(("n", ["N"], None), (v, ["R"], "r"))),
        "QB.tuple.path_edge_var": lambda v: sel(pat(("n", ["N"], None), ("out", ["R"], v))),
        "QB.tuple.path_edge_types": lambda v: sel(pat(("n", ["N"], None), ("out", v, "r"))),
        "QB.tuple.path_edge_hops": lambda v: sel(
            (
                "pattern_comp",
                [
                    ["node", "n", ["N"], None],
                    ["edge", "out", ["R"], "r", None, v],
                ],
                None,
                ("ident", "n"),
            )
        ),
    }.items():
        add(name, fn_call)

    # --- Schema registry methods ---
    def fresh_reg():
        registry = m.NativeSchemaRegistry()
        registry.register_node_with_identity("Person", "Person", ["Person"], {})
        registry.register_node_with_identity("T", "T", ["T"], {})
        return registry

    catalog_schema_calls = [
        ("register_node.name", lambda v: m.NativeSchemaRegistry().register_node(v, ["N"], {})),
        ("register_node.labels", lambda v: m.NativeSchemaRegistry().register_node("N", v, {})),
        (
            "register_node.primary_key",
            lambda v: m.NativeSchemaRegistry().register_node(
                "N", ["N"], {"id": {"type": "int"}}, primary_key=v
            ),
        ),
        (
            "register_node.description",
            lambda v: m.NativeSchemaRegistry().register_node("N", ["N"], {}, description=v),
        ),
        (
            "register_node_with_identity.model_id",
            lambda v: m.NativeSchemaRegistry().register_node_with_identity(v, "N", ["N"], {}),
        ),
        (
            "register_node_with_identity.name",
            lambda v: m.NativeSchemaRegistry().register_node_with_identity("m", v, ["N"], {}),
        ),
        (
            "register_node_with_identity.labels",
            lambda v: m.NativeSchemaRegistry().register_node_with_identity("m", "N", v, {}),
        ),
        (
            "register_node_with_identity.description",
            lambda v: m.NativeSchemaRegistry().register_node_with_identity(
                "m", "N", ["N"], {}, description=v
            ),
        ),
        (
            "register_relationship_declarations.model",
            lambda v: fresh_reg().register_relationship_declarations(v, []),
        ),
        (
            "register_relationship.name",
            lambda v: m.NativeSchemaRegistry().register_relationship(v, "R", fields={}),
        ),
        (
            "register_relationship.type_name",
            lambda v: m.NativeSchemaRegistry().register_relationship("R", v, fields={}),
        ),
        (
            "register_relationship.source_labels",
            lambda v: m.NativeSchemaRegistry().register_relationship(
                "R", "R", source_labels=v, fields={}
            ),
        ),
        (
            "register_relationship.target_labels",
            lambda v: m.NativeSchemaRegistry().register_relationship(
                "R", "R", target_labels=v, fields={}
            ),
        ),
        (
            "register_relationship.model_id",
            lambda v: m.NativeSchemaRegistry().register_relationship(
                "R", "R", fields={}, model_id=v
            ),
        ),
        (
            "register_relationship.description",
            lambda v: m.NativeSchemaRegistry().register_relationship(
                "R", "R", fields={}, description=v
            ),
        ),
        ("get_node", lambda v: m.NativeSchemaRegistry().get_node(v)),
        ("primary_key_for", lambda v: m.NativeSchemaRegistry().primary_key_for(v)),
        ("merge_key_for.model_id", lambda v: m.NativeSchemaRegistry().merge_key_for(v, [], [])),
        ("merge_key_for.supplied", lambda v: m.NativeSchemaRegistry().merge_key_for("m", v, [])),
        ("merge_key_for.defaulted", lambda v: m.NativeSchemaRegistry().merge_key_for("m", [], v)),
        ("get_node_by_label", lambda v: m.NativeSchemaRegistry().get_node_by_label(v)),
        ("resolve_signature", lambda v: m.NativeSchemaRegistry().resolve_signature(v)),
        ("get_relationship", lambda v: m.NativeSchemaRegistry().get_relationship(v)),
        (
            "get_relationship_by_type",
            lambda v: m.NativeSchemaRegistry().get_relationship_by_type(v),
        ),
        ("has_node", lambda v: m.NativeSchemaRegistry().has_node(v)),
        ("has_relationship", lambda v: m.NativeSchemaRegistry().has_relationship(v)),
        ("remove_node", lambda v: m.NativeSchemaRegistry().remove_node(v)),
        ("remove_relationship", lambda v: m.NativeSchemaRegistry().remove_relationship(v)),
    ]
    for name, fn_call in catalog_schema_calls:
        add(f"Schema.{name}", fn_call)

    def node_schema(**kw):
        value = {"name": "N", "labels": ["N"], "fields": {}}
        value.update(kw)
        return value

    def rel_schema(**kw):
        value = {"name": "R", "type_name": "R", "fields": {}}
        value.update(kw)
        return value

    def decl_dict(**kw):
        value = {"name": "r", "rel_type": "R", "target_model": "T"}
        value.update(kw)
        return value

    def ft_dict(**kw):
        value = {"name": "idx", "properties": ["p"]}
        value.update(kw)
        return value

    def field_obj(name="id", **kw):
        value = {"name": name, "type": "str"}
        value.update(kw)
        return value

    def field_ns(**kw):
        value = {"name": "f", "type": "str"}
        value.update(kw)
        return SimpleNamespace(**value)

    schema_dict_cases = {
        "node_schema.name": lambda v: m.NativeSchemaRegistry().register_node_schema(
            node_schema(name=v)
        ),
        "node_schema.labels": lambda v: m.NativeSchemaRegistry().register_node_schema(
            node_schema(labels=v)
        ),
        "node_schema.primary_key": lambda v: m.NativeSchemaRegistry().register_node_schema(
            node_schema(primary_key=v)
        ),
        "node_schema.description": lambda v: m.NativeSchemaRegistry().register_node_schema(
            node_schema(description=v)
        ),
        "node_schema.field_key": lambda v: m.NativeSchemaRegistry().register_node_schema(
            node_schema(fields={v: {"type": "str"}})
        ),
        "node_schema.field_name": lambda v: m.NativeSchemaRegistry().register_node_schema(
            node_schema(fields={"f": field_obj(name=v)})
        ),
        "node_schema.field_type": lambda v: m.NativeSchemaRegistry().register_node_schema(
            node_schema(fields={"f": field_obj(type=v)})
        ),
        "node_schema.field_element_type": lambda v: m.NativeSchemaRegistry().register_node_schema(
            node_schema(fields={"f": field_obj(type="list", element_type=v)})
        ),
        "node_schema.field_index_type": lambda v: m.NativeSchemaRegistry().register_node_schema(
            node_schema(fields={"f": field_obj(index_type=v)})
        ),
        "node_schema.field_description": lambda v: m.NativeSchemaRegistry().register_node_schema(
            node_schema(fields={"f": field_obj(description=v)})
        ),
        "node_schema.field_index_name": lambda v: m.NativeSchemaRegistry().register_node_schema(
            node_schema(fields={"f": field_obj(dimensions=3, index_name=v)})
        ),
        "node_schema.field_similarity": lambda v: m.NativeSchemaRegistry().register_node_schema(
            node_schema(fields={"f": field_obj(dimensions=3, similarity=v)})
        ),
        "node_schema.fulltext_name": lambda v: m.NativeSchemaRegistry().register_node_schema(
            node_schema(fulltext_indexes=[ft_dict(name=v)])
        ),
        "node_schema.fulltext_properties": lambda v: m.NativeSchemaRegistry().register_node_schema(
            node_schema(fulltext_indexes=[ft_dict(properties=v)])
        ),
        "node_schema.fulltext_analyzer": lambda v: m.NativeSchemaRegistry().register_node_schema(
            node_schema(fulltext_indexes=[ft_dict(analyzer=v)])
        ),
        "node_schema.relationship_decl_name": lambda v: (
            m.NativeSchemaRegistry().register_node_schema(
                node_schema(relationship_declarations=[decl_dict(name=v)])
            )
        ),
        "node_schema.relationship_decl_type": lambda v: (
            m.NativeSchemaRegistry().register_node_schema(
                node_schema(relationship_declarations=[decl_dict(rel_type=v)])
            )
        ),
        "node_schema.relationship_decl_direction": lambda v: (
            m.NativeSchemaRegistry().register_node_schema(
                node_schema(relationship_declarations=[decl_dict(direction=v)])
            )
        ),
        "node_schema.relationship_decl_target": lambda v: (
            m.NativeSchemaRegistry().register_node_schema(
                node_schema(relationship_declarations=[decl_dict(target_model=v)])
            )
        ),
        "node_schema.relationship_decl_model": lambda v: (
            m.NativeSchemaRegistry().register_node_schema(
                node_schema(relationship_declarations=[decl_dict(relationship_model=v)])
            )
        ),
        "rel_schema.name": lambda v: m.NativeSchemaRegistry().register_relationship_schema(
            rel_schema(name=v)
        ),
        "rel_schema.type_name": lambda v: m.NativeSchemaRegistry().register_relationship_schema(
            rel_schema(type_name=v)
        ),
        "rel_schema.source_labels": lambda v: m.NativeSchemaRegistry().register_relationship_schema(
            rel_schema(source_labels=v)
        ),
        "rel_schema.target_labels": lambda v: m.NativeSchemaRegistry().register_relationship_schema(
            rel_schema(target_labels=v)
        ),
        "rel_schema.model_id": lambda v: m.NativeSchemaRegistry().register_relationship_schema(
            rel_schema(model_id=v)
        ),
        "rel_schema.description": lambda v: m.NativeSchemaRegistry().register_relationship_schema(
            rel_schema(description=v)
        ),
        "rel_schema.field_key": lambda v: m.NativeSchemaRegistry().register_relationship_schema(
            rel_schema(fields={v: {"type": "str"}})
        ),
        "rel_schema.field_name": lambda v: m.NativeSchemaRegistry().register_relationship_schema(
            rel_schema(fields={"f": field_obj(name=v)})
        ),
        "rel_schema.field_type": lambda v: m.NativeSchemaRegistry().register_relationship_schema(
            rel_schema(fields={"f": field_obj(type=v)})
        ),
        "rel_schema.fulltext_name": lambda v: m.NativeSchemaRegistry().register_relationship_schema(
            rel_schema(fulltext_indexes=[ft_dict(name=v)])
        ),
        "rel_schema.fulltext_properties": lambda v: (
            m.NativeSchemaRegistry().register_relationship_schema(
                rel_schema(fulltext_indexes=[ft_dict(properties=v)])
            )
        ),
        "rel_schema.fulltext_analyzer": lambda v: (
            m.NativeSchemaRegistry().register_relationship_schema(
                rel_schema(fulltext_indexes=[ft_dict(analyzer=v)])
            )
        ),
        "emit_node_schema.field_key": lambda v: m.emit_cypher_node_ddl(
            node_schema(fields={v: {"type": "str"}})
        ),
        "emit_rel_schema.field_key": lambda v: m.emit_cypher_rel_ddl(
            rel_schema(fields={v: {"type": "str"}})
        ),
        "node_class.name": lambda v: m.emit_cypher_node_ddl(
            SimpleNamespace(__name__=v, __labels__=["N"], _schema_fields={})
        ),
        "node_class.labels": lambda v: m.emit_cypher_node_ddl(
            SimpleNamespace(__name__="N", __labels__=v, _schema_fields={})
        ),
        "node_class.field_key": lambda v: m.emit_cypher_node_ddl(
            SimpleNamespace(__name__="N", __labels__=["N"], _schema_fields={v: {"type": "str"}})
        ),
        "rel_class.name": lambda v: m.emit_cypher_rel_ddl(
            SimpleNamespace(__name__=v, __type__="R", _schema_fields={})
        ),
        "rel_class.type": lambda v: m.emit_cypher_rel_ddl(
            SimpleNamespace(__name__="R", __type__=v, _schema_fields={})
        ),
        "rel_class.source_labels": lambda v: m.emit_cypher_rel_ddl(
            SimpleNamespace(__name__="R", __type__="R", __source_labels__=v, _schema_fields={})
        ),
        "rel_class.target_labels": lambda v: m.emit_cypher_rel_ddl(
            SimpleNamespace(__name__="R", __type__="R", __target_labels__=v, _schema_fields={})
        ),
        "rel_class.field_key": lambda v: m.emit_cypher_rel_ddl(
            SimpleNamespace(__name__="R", __type__="R", _schema_fields={v: {"type": "str"}})
        ),
    }
    for name, fn_call in schema_dict_cases.items():
        list_value = (
            ["p"]
            if name.endswith("fulltext_properties")
            else (["L"] if name.endswith(("source_labels", "target_labels", "labels")) else None)
        )
        add(f"SchemaDict.{name}", fn_call, list_value=list_value)

    rel_decl_base = {"name": "r", "rel_type": "R", "target_model": "T"}
    for field, attrs in {
        "name": {"rel_type": "R", "target_model": "T"},
        "rel_type": {"name": "r", "target_model": "T"},
        "type_name": {"name": "r", "target_model": "T"},
        "direction": {"name": "r", "rel_type": "R", "target_model": "T"},
        "target_model": {"name": "r", "rel_type": "R"},
        "target": {"name": "r", "rel_type": "R"},
        "relationship_model": rel_decl_base,
        "model": rel_decl_base,
    }.items():
        add(
            f"SchemaDict.rel_decl_obj.{field}",
            lambda v, field=field, attrs=attrs: fresh_reg().register_relationship_declarations(
                "Person", [SimpleNamespace(**{**attrs, field: v})]
            ),
        )
    add(
        "SchemaDict.rel_decl_dict.direction",
        lambda v: fresh_reg().register_relationship_declarations(
            "Person", [decl_dict(direction=v)]
        ),
    )
    for field in ["name", "analyzer"]:
        add(
            f"SchemaDict.fulltext_obj.{field}",
            lambda v, field=field: m.NativeSchemaRegistry().register_node(
                "N",
                ["N"],
                {"id": {"type": "int"}},
                fulltext_indexes=[
                    SimpleNamespace(**{"name": "idx", "properties": ["p"], field: v})
                ],
            ),
        )
    field_obj_cases = {
        "SchemaDict.field_obj.name": lambda v: m.NativeSchemaRegistry().register_node_schema(
            {"name": "N", "labels": ["N"], "fields": {"f": field_ns(name=v)}}
        ),
        "SchemaDict.field_obj.type": lambda v: m.NativeSchemaRegistry().register_node_schema(
            {"name": "N", "labels": ["N"], "fields": {"f": field_ns(type=v)}}
        ),
        "SchemaDict.field_obj.type_annotation": lambda v: (
            m.NativeSchemaRegistry().register_node_schema(
                {"name": "N", "labels": ["N"], "fields": {"f": field_ns(type_annotation=v)}}
            )
        ),
        "SchemaDict.field_obj.index_type": lambda v: m.NativeSchemaRegistry().register_node_schema(
            {"name": "N", "labels": ["N"], "fields": {"f": field_ns(index_type=v)}}
        ),
        "SchemaDict.field_obj.index_name": lambda v: m.NativeSchemaRegistry().register_node_schema(
            {"name": "N", "labels": ["N"], "fields": {"f": field_ns(dimensions=3, index_name=v)}}
        ),
        "SchemaDict.field_obj.similarity": lambda v: m.NativeSchemaRegistry().register_node_schema(
            {"name": "N", "labels": ["N"], "fields": {"f": field_ns(dimensions=3, similarity=v)}}
        ),
        "SchemaDict.field_obj.description": lambda v: m.NativeSchemaRegistry().register_node_schema(
            {"name": "N", "labels": ["N"], "fields": {"f": field_ns(description=v)}}
        ),
    }
    for name, fn_call in field_obj_cases.items():
        add(name, fn_call)

    # --- Bulk compile functions ---
    bulk = [
        (
            "Bulk.create.labels",
            "compile_bulk_create",
            {"labels": ["L"], "properties": ["p"]},
            "labels",
            ["L"],
        ),
        (
            "Bulk.create.properties",
            "compile_bulk_create",
            {"labels": ["L"], "properties": ["p"]},
            "properties",
            ["p"],
        ),
        (
            "Bulk.create.batch_param",
            "compile_bulk_create",
            {"labels": ["L"], "properties": ["p"]},
            "batch_param",
            None,
        ),
        (
            "Bulk.create.row_alias",
            "compile_bulk_create",
            {"labels": ["L"], "properties": ["p"]},
            "row_alias",
            None,
        ),
        (
            "Bulk.create.dialect",
            "compile_bulk_create",
            {"labels": ["L"], "properties": ["p"]},
            "dialect",
            None,
        ),
        (
            "Bulk.create.graph_name",
            "compile_bulk_create",
            {"labels": ["L"], "properties": ["p"]},
            "graph_name",
            None,
        ),
        (
            "Bulk.merge.label",
            "compile_bulk_merge",
            {"label": "L", "key_property": "k", "properties": ["p"]},
            "label",
            None,
        ),
        (
            "Bulk.merge.key_property",
            "compile_bulk_merge",
            {"label": "L", "key_property": "k", "properties": ["p"]},
            "key_property",
            None,
        ),
        (
            "Bulk.merge.properties",
            "compile_bulk_merge",
            {"label": "L", "key_property": "k", "properties": ["p"]},
            "properties",
            ["p"],
        ),
        (
            "Bulk.merge.batch_param",
            "compile_bulk_merge",
            {"label": "L", "key_property": "k", "properties": ["p"]},
            "batch_param",
            None,
        ),
        (
            "Bulk.merge.row_alias",
            "compile_bulk_merge",
            {"label": "L", "key_property": "k", "properties": ["p"]},
            "row_alias",
            None,
        ),
        (
            "Bulk.merge.dialect",
            "compile_bulk_merge",
            {"label": "L", "key_property": "k", "properties": ["p"]},
            "dialect",
            None,
        ),
        (
            "Bulk.merge.graph_name",
            "compile_bulk_merge",
            {"label": "L", "key_property": "k", "properties": ["p"]},
            "graph_name",
            None,
        ),
        (
            "Bulk.merge_create_only.label",
            "compile_bulk_merge_create_only",
            {
                "label": "L",
                "key_property": "k",
                "properties": ["p"],
                "create_only_properties": ["c"],
            },
            "label",
            None,
        ),
        (
            "Bulk.merge_create_only.key_property",
            "compile_bulk_merge_create_only",
            {
                "label": "L",
                "key_property": "k",
                "properties": ["p"],
                "create_only_properties": ["c"],
            },
            "key_property",
            None,
        ),
        (
            "Bulk.merge_create_only.properties",
            "compile_bulk_merge_create_only",
            {
                "label": "L",
                "key_property": "k",
                "properties": ["p"],
                "create_only_properties": ["c"],
            },
            "properties",
            ["p"],
        ),
        (
            "Bulk.merge_create_only.create_only_properties",
            "compile_bulk_merge_create_only",
            {
                "label": "L",
                "key_property": "k",
                "properties": ["p"],
                "create_only_properties": ["c"],
            },
            "create_only_properties",
            ["c"],
        ),
        (
            "Bulk.merge_create_only.dialect",
            "compile_bulk_merge_create_only",
            {
                "label": "L",
                "key_property": "k",
                "properties": ["p"],
                "create_only_properties": ["c"],
            },
            "dialect",
            None,
        ),
        (
            "Bulk.merge_create_only.graph_name",
            "compile_bulk_merge_create_only",
            {
                "label": "L",
                "key_property": "k",
                "properties": ["p"],
                "create_only_properties": ["c"],
            },
            "graph_name",
            None,
        ),
        (
            "Bulk.merge_labels.label",
            "compile_bulk_merge_labels",
            {
                "label": "L",
                "key_property": "k",
                "properties": ["p"],
                "create_only_properties": ["c"],
                "extra_labels": ["E"],
            },
            "label",
            None,
        ),
        (
            "Bulk.merge_labels.key_property",
            "compile_bulk_merge_labels",
            {
                "label": "L",
                "key_property": "k",
                "properties": ["p"],
                "create_only_properties": ["c"],
                "extra_labels": ["E"],
            },
            "key_property",
            None,
        ),
        (
            "Bulk.merge_labels.properties",
            "compile_bulk_merge_labels",
            {
                "label": "L",
                "key_property": "k",
                "properties": ["p"],
                "create_only_properties": ["c"],
                "extra_labels": ["E"],
            },
            "properties",
            ["p"],
        ),
        (
            "Bulk.merge_labels.create_only_properties",
            "compile_bulk_merge_labels",
            {
                "label": "L",
                "key_property": "k",
                "properties": ["p"],
                "create_only_properties": ["c"],
                "extra_labels": ["E"],
            },
            "create_only_properties",
            ["c"],
        ),
        (
            "Bulk.merge_labels.extra_labels",
            "compile_bulk_merge_labels",
            {
                "label": "L",
                "key_property": "k",
                "properties": ["p"],
                "create_only_properties": ["c"],
                "extra_labels": ["E"],
            },
            "extra_labels",
            ["E"],
        ),
        (
            "Bulk.merge_labels.dialect",
            "compile_bulk_merge_labels",
            {
                "label": "L",
                "key_property": "k",
                "properties": ["p"],
                "create_only_properties": ["c"],
                "extra_labels": ["E"],
            },
            "dialect",
            None,
        ),
        (
            "Bulk.merge_labels.graph_name",
            "compile_bulk_merge_labels",
            {
                "label": "L",
                "key_property": "k",
                "properties": ["p"],
                "create_only_properties": ["c"],
                "extra_labels": ["E"],
            },
            "graph_name",
            None,
        ),
        (
            "Bulk.create_rel.rel_type",
            "compile_bulk_create_rel",
            {
                "rel_type": "R",
                "properties": ["p"],
                "from_label": "A",
                "from_key": "a",
                "to_label": "B",
                "to_key": "b",
            },
            "rel_type",
            None,
        ),
        (
            "Bulk.create_rel.properties",
            "compile_bulk_create_rel",
            {
                "rel_type": "R",
                "properties": ["p"],
                "from_label": "A",
                "from_key": "a",
                "to_label": "B",
                "to_key": "b",
            },
            "properties",
            ["p"],
        ),
        (
            "Bulk.create_rel.from_label",
            "compile_bulk_create_rel",
            {
                "rel_type": "R",
                "properties": ["p"],
                "from_label": "A",
                "from_key": "a",
                "to_label": "B",
                "to_key": "b",
            },
            "from_label",
            None,
        ),
        (
            "Bulk.create_rel.from_key",
            "compile_bulk_create_rel",
            {
                "rel_type": "R",
                "properties": ["p"],
                "from_label": "A",
                "from_key": "a",
                "to_label": "B",
                "to_key": "b",
            },
            "from_key",
            None,
        ),
        (
            "Bulk.create_rel.to_label",
            "compile_bulk_create_rel",
            {
                "rel_type": "R",
                "properties": ["p"],
                "from_label": "A",
                "from_key": "a",
                "to_label": "B",
                "to_key": "b",
            },
            "to_label",
            None,
        ),
        (
            "Bulk.create_rel.to_key",
            "compile_bulk_create_rel",
            {
                "rel_type": "R",
                "properties": ["p"],
                "from_label": "A",
                "from_key": "a",
                "to_label": "B",
                "to_key": "b",
            },
            "to_key",
            None,
        ),
        (
            "Bulk.create_rel.batch_param",
            "compile_bulk_create_rel",
            {
                "rel_type": "R",
                "properties": ["p"],
                "from_label": "A",
                "from_key": "a",
                "to_label": "B",
                "to_key": "b",
            },
            "batch_param",
            None,
        ),
        (
            "Bulk.create_rel.row_alias",
            "compile_bulk_create_rel",
            {
                "rel_type": "R",
                "properties": ["p"],
                "from_label": "A",
                "from_key": "a",
                "to_label": "B",
                "to_key": "b",
            },
            "row_alias",
            None,
        ),
        (
            "Bulk.create_rel.dialect",
            "compile_bulk_create_rel",
            {
                "rel_type": "R",
                "properties": ["p"],
                "from_label": "A",
                "from_key": "a",
                "to_label": "B",
                "to_key": "b",
            },
            "dialect",
            None,
        ),
        (
            "Bulk.create_rel.graph_name",
            "compile_bulk_create_rel",
            {
                "rel_type": "R",
                "properties": ["p"],
                "from_label": "A",
                "from_key": "a",
                "to_label": "B",
                "to_key": "b",
            },
            "graph_name",
            None,
        ),
    ]
    for name, method, kwargs, param, list_value in bulk:
        add(
            name,
            lambda v, method=method, kwargs=kwargs, param=param: getattr(m, method)(
                **{**kwargs, param: v}
            ),
            list_value=list_value,
        )

    # --- Query Spec conversion ---
    def spec_proj(value, alias="x"):
        return {"spec_version": 1, "projections": [["expr", ["lit", value], alias]]}

    add("Spec.lit_value", lambda v: m.compile_query_from_spec(spec_proj(v), "cypher"))
    add("Spec.lit_nested_list", lambda v: m.compile_query_from_spec(spec_proj([v]), "cypher"))
    add("Spec.lit_dict_key", lambda v: m.compile_query_from_spec(spec_proj({v: 1}), "cypher"))
    add("Spec.alias", lambda v: m.compile_query_from_spec(spec_proj(1, v), "cypher"))

    # --- Python SDK expression export ---
    add("SDK.prop_var", lambda v: ex.prop(v, "p").to_spec())
    add("SDK.prop_prop", lambda v: ex.prop("n", v).to_spec())
    add("SDK.ident", lambda v: ex.ident(v).to_spec())
    add("SDK.param", lambda v: ex.param(v).to_spec())
    add("SDK.fn_call_name", lambda v: fn.call(v, lit(1)).to_spec())
    add("SDK.fn_call_arg", lambda v: fn.call("f", lit(v)).to_spec())
    add("SDK.map_key", lambda v: map_({v: 1}).to_spec())
    add("SDK.label", lambda v: ex.label(v).to_spec())
    add("SDK.label_predicate_var", lambda v: ex.has_label(v, "L").to_spec())
    add("SDK.label_predicate_label", lambda v: ex.has_label("n", v).to_spec())
    add("SDK.alias", lambda v: ex.prop("n", "x").as_(v).to_spec())
    add("SDK.lit", lambda v: lit(v).to_spec())
    add("SDK.lit_list", lambda v: lit([v]).to_spec())
    add("SDK.lit_dict_key", lambda v: lit({v: 1}).to_spec())
    add("SDK.lit_dict_value", lambda v: lit({"k": v}).to_spec())
    add("SDK.lit_to_spec_dict", lambda v: lit(v).to_spec_dict())
    add("SDK.list_comp_var", lambda v: ex.list_comprehension(v, lit([1])).to_spec())
    add("SDK.agg_target", lambda v: ex.AggregationExpr(v, "f", "count").to_spec())
    add("SDK.agg_field", lambda v: ex.AggregationExpr("n", v, "count").to_spec())
    add(
        "SDK.map_proj_prop", lambda v: ex.MapProjectionExpr(ex.ident("n"), [v], False, {}).to_spec()
    )
    add(
        "SDK.map_proj_key",
        lambda v: ex.MapProjectionExpr(ex.ident("n"), [], False, {v: lit(1)}).to_spec(),
    )
    add("SDK.function_name", lambda v: ex.FunctionExpr(v, []).to_spec())
    add("SDK.bound_field_target", lambda v: BoundField(v, "x").to_spec())
    add("SDK.bound_field_target_to_spec_dict", lambda v: BoundField(v, "x").to_spec_dict())
    add("SDK.bound_field_property", lambda v: BoundField("n", v).to_spec())
    add("SDK.predicate_target", lambda v: PredicateExpr(v, "x", "eq", 1).to_spec())
    add("SDK.predicate_property", lambda v: PredicateExpr("n", v, "eq", 1).to_spec())
    add("SDK.binary_operator", lambda v: ex.BinaryExpr(lit(1), v, lit(2)).to_spec())
    add(
        "SDK.binary_operator_to_spec_dict",
        lambda v: ex.BinaryExpr(lit(1), v, lit(2)).to_spec_dict(),
    )
    add("SDK.unary_operator", lambda v: ex.UnaryExpr(v, lit(1)).to_spec())
    add("SDK.unary_operator_to_spec_dict", lambda v: ex.UnaryExpr(v, lit(1)).to_spec_dict())
    add(
        "SDK.mutated_literal_list",
        lambda v: (lambda e: (e.value.append(v), e.to_spec())[1])(lit([])),
    )
    add(
        "SDK.mutated_literal_value",
        lambda v: (lambda e: (setattr(e, "value", v), e.to_spec())[1])(lit("ok")),
    )
    add(
        "SDK.mutated_agg_func",
        lambda v: (lambda e: (setattr(e, "func", v), e.to_spec())[1])(
            ex.AggregationExpr("n", "f", "count")
        ),
    )
    add(
        "SDK.label_compiled",
        lambda v: voyager_ogm.Query().return_(x=lit(v)).compile("cypher")["statement"],
    )
    return cases


CASES = _build_cases()
_MAIN_RESULTS = _main_results()


@pytest.mark.parametrize(
    ("name", "list_value", "fn_call"),
    CASES,
    ids=[name for name, _, _ in CASES],
)
def test_non_surrogate_inputs_match_origin_main(name, list_value, fn_call) -> None:
    expected_row = _MAIN_RESULTS[name]
    for label, raw_value in NON_SURROGATE_INPUTS:
        value = (
            list_value
            if (label == "list" and list_value is not None)
            else (["L"] if label == "list" else raw_value)
        )
        actual = _outcome(fn_call, value)
        assert actual == expected_row[label], (name, label, actual, expected_row[label])


@pytest.mark.parametrize(
    ("name", "list_value", "fn_call"),
    CASES,
    ids=[name for name, _, _ in CASES],
)
def test_lone_surrogate_column_raises_invalid_input(name, list_value, fn_call) -> None:
    with pytest.raises(VoyagerInputValueError) as exc_info:
        fn_call(SURROGATE)
    assert exc_info.value.code == "INVALID_INPUT", name
    assert "surrogate" in str(exc_info.value).lower(), name
