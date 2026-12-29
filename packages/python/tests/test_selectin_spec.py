"""Unit and live parity tests for ``NativeQueryBuilder.selectin_relationship``."""

from __future__ import annotations

import json
import os
import socket
import uuid
from typing import TYPE_CHECKING, Literal

import pytest
from conftest import get_test_host
from voyager_ogm import (
    CompiledQuery,
    Query,
    Session,
    VoyagerError,
    compile_query_from_spec,
    create_bridge,
    fn,
    ident,
)
from voyager_ogm._voyager_rs import AstExpr, NativeQueryBuilder
from voyager_ogm.bridge import DuckDbBridge
from voyager_ogm.models import Field, Mapped, Node

if TYPE_CHECKING:
    from voyager_ogm._voyager_rs import _SelectInLoadSpec

DirectionStr = Literal["outgoing", "incoming", "undirected", "->", "<-", "-"]

HOST = get_test_host()
PW = "voyagerpass123"
NEO4J_5_PORT = 7687
NEO4J_2026_PORT = 7691
MEMGRAPH_PORT = 7688
FALKORDB_PORT = 6379
AGE_PORT = 5455
PG19_PORT = 5456
PREFIX = "zz_impl294_"


def _graph_name(dialect: str) -> str:
    return "age_graph" if dialect in ("age", "apache_age", "postgres_age") else "g"


def _reachable(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.5):
            return True
    except OSError:
        return False


def _skip_or_fail(port: int, name: str) -> None:
    if _reachable(port):
        return
    message = f"{name} is not reachable on {HOST}:{port}"
    if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
        pytest.fail(message)
    pytest.skip(message)


def _base_spec(direction: DirectionStr = "outgoing") -> _SelectInLoadSpec:
    return {
        "source_variable": "src",
        "source_labels": ["Person"],
        "source_key": "id",
        "source_key_alias": "__voyager_src_key",
        "keys_param": "keys",
        "rel_type": "KNOWS",
        "direction": direction,
        "rel_variable": "rel",
        "target_variable": "dst",
        "target_labels": ["Person"],
        "target_columns": [("id", "id"), ("name", "name"), ("age", "age")],
        "edge_columns": [("since", "__voyager_rel_since")],
        "target_element_id_alias": "__voyager_dst_eid",
        "target_labels_alias": "__voyager_dst_labels",
        "edge_element_id_alias": "__voyager_rel_eid",
    }


def _decode_age(value: object) -> object:
    if not isinstance(value, str):
        return value
    try:
        return json.loads(value)
    except (json.JSONDecodeError, ValueError):
        return value


def test_pyo3_selectin_compiles_all_dialects_and_directions() -> None:
    directions: tuple[tuple[DirectionStr, str, str], ...] = (
        ("outgoing", "-[rel:KNOWS]->", '-["rel" IS "KNOWS"]->'),
        ("incoming", "<-[rel:KNOWS]-", '<-["rel" IS "KNOWS"]-'),
        ("undirected", "-[rel:KNOWS]-", '-["rel" IS "KNOWS"]-'),
        ("->", "-[rel:KNOWS]->", '-["rel" IS "KNOWS"]->'),
        ("<-", "<-[rel:KNOWS]-", '<-["rel" IS "KNOWS"]-'),
        ("-", "-[rel:KNOWS]-", '-["rel" IS "KNOWS"]-'),
    )
    for direction, cypher_edge, pgq_edge in directions:
        nb = NativeQueryBuilder()
        nb.selectin_relationship(_base_spec(direction))

        for dialect in ("cypher", "cypher_25"):
            compiled = nb.compile(dialect=dialect)
            assert compiled["parameters"] == {}
            assert compiled["statement"] == (
                f"MATCH (src:Person){cypher_edge}(dst:Person) "
                "WHERE src.id IN $keys "
                "RETURN src.id AS __voyager_src_key, dst.id AS id, dst.name AS name, "
                "dst.age AS age, rel.since AS __voyager_rel_since, "
                "elementId(dst) AS __voyager_dst_eid, labels(dst) AS __voyager_dst_labels, "
                "elementId(rel) AS __voyager_rel_eid"
            )
            assert [c["name"] for c in compiled["columns"]] == [
                "__voyager_src_key",
                "id",
                "name",
                "age",
                "__voyager_rel_since",
                "__voyager_dst_eid",
                "__voyager_dst_labels",
                "__voyager_rel_eid",
            ]

        falkor = nb.compile(dialect="falkordb")
        assert falkor["statement"] == (
            f"MATCH (src:Person){cypher_edge}(dst:Person) "
            "WHERE src.id IN $keys "
            "RETURN src.id AS __voyager_src_key, dst.id AS id, dst.name AS name, "
            "dst.age AS age, rel.since AS __voyager_rel_since, "
            "id(dst) AS __voyager_dst_eid, labels(dst) AS __voyager_dst_labels, "
            "id(rel) AS __voyager_rel_eid"
        )

        age = nb.compile(dialect="age", graph_name="age_graph")
        assert age["statement"] == (
            f"SELECT * FROM cypher('age_graph', $$ MATCH (src:Person){cypher_edge}(dst:Person) "
            "WHERE src.id IN $keys "
            "RETURN src.id AS __voyager_src_key, dst.id AS id, dst.name AS name, "
            "dst.age AS age, rel.since AS __voyager_rel_since, "
            "id(dst) AS __voyager_dst_eid, labels(dst) AS __voyager_dst_labels, "
            "id(rel) AS __voyager_rel_eid $$, %s) "
            'AS ("__voyager_src_key" agtype, "id" agtype, "name" agtype, "age" agtype, '
            '"__voyager_rel_since" agtype, "__voyager_dst_eid" agtype, '
            '"__voyager_dst_labels" agtype, "__voyager_rel_eid" agtype)'
        )

        for pgq_dialect in ("sql_pgq", "duck_pgq"):
            pgq = nb.compile(dialect=pgq_dialect, graph_name="g")
            membership = (
                'CASE WHEN ($keys) IS NULL THEN NULL ELSE "src"."id" = ANY($keys) END'
                if pgq_dialect == "duck_pgq"
                else '"src"."id" = ANY($keys)'
            )
            assert pgq["statement"] == (
                f'SELECT * FROM GRAPH_TABLE (g MATCH ("src" IS "Person") {pgq_edge} '
                f'("dst" IS "Person") WHERE {membership} '
                'COLUMNS ("src"."id" AS "__voyager_src_key", "dst"."id" AS "id", '
                '"dst"."name" AS "name", "dst"."age" AS "age", '
                '"rel"."since" AS "__voyager_rel_since"))'
            )
            assert [c["name"] for c in pgq["columns"]] == [
                "__voyager_src_key",
                "id",
                "name",
                "age",
                "__voyager_rel_since",
            ]

        iso = nb.compile(dialect="iso_gql")
        assert iso["statement"] == (
            f"MATCH (src:Person){cypher_edge}(dst:Person) "
            "WHERE src.id IN $keys "
            "RETURN src.id AS __voyager_src_key, dst.id AS id, dst.name AS name, "
            "dst.age AS age, rel.since AS __voyager_rel_since"
        )
        assert [c["name"] for c in iso["columns"]] == [
            "__voyager_src_key",
            "id",
            "name",
            "age",
            "__voyager_rel_since",
        ]


def test_pyo3_selectin_omitted_optional_fields_and_field_aliases() -> None:
    nb = NativeQueryBuilder()
    nb.selectin_relationship(
        {
            "source_variable": "src",
            "source_labels": ["Person"],
            "source_key": "id",
            "source_key_alias": "__voyager_src_key",
            "keys_param": "keys",
            "rel_type": "ACTED_IN",
            "direction": "outgoing",
            "rel_variable": "rel",
            "target_variable": "dst",
            "target_labels": ["Movie"],
            "target_columns": [("movie_title", "title"), ("release_year", "year")],
        }
    )
    compiled = nb.compile(dialect="cypher")
    assert compiled["statement"] == (
        "MATCH (src:Person)-[rel:ACTED_IN]->(dst:Movie) "
        "WHERE src.id IN $keys "
        "RETURN src.id AS __voyager_src_key, dst.movie_title AS title, dst.release_year AS year"
    )


def test_pyo3_selectin_multilabel_and_validation_errors() -> None:
    nb_multi = NativeQueryBuilder()
    nb_multi.selectin_relationship(
        {
            "source_variable": "src",
            "source_labels": ["Person"],
            "source_key": "id",
            "source_key_alias": "__voyager_src_key",
            "keys_param": "keys",
            "rel_type": "KNOWS",
            "direction": "outgoing",
            "rel_variable": "rel",
            "target_variable": "dst",
            "target_labels": ["Person", "Employee"],
            "target_columns": [("id", "id")],
        }
    )
    assert "(dst:Person:Employee)" in nb_multi.compile(dialect="cypher")["statement"]
    assert "(dst:Person&Employee)" in nb_multi.compile(dialect="iso_gql")["statement"]
    for dialect in ("age", "sql_pgq", "duck_pgq"):
        with pytest.raises(VoyagerError) as exc_info:
            nb_multi.compile(dialect=dialect, graph_name=_graph_name(dialect))
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"

    # Missing required key -> INVALID_SPEC
    nb = NativeQueryBuilder()
    method_name = "selectin_relationship"
    with pytest.raises(VoyagerError) as missing_exc:
        getattr(nb, method_name)({"source_variable": "src"})
    assert missing_exc.value.code == "INVALID_SPEC"

    # Empty / reserved / duplicate fields -> INVALID_CLAUSE
    bad_patches: tuple[dict[str, object], ...] = (
        {"source_variable": ""},
        {"source_key": ""},
        {"source_key_alias": ""},
        {"keys_param": ""},
        {"keys_param": "__v0"},
        {"rel_type": ""},
        {"rel_variable": ""},
        {"target_variable": ""},
        {"target_columns": []},
        {"target_element_id_alias": ""},
        {"target_labels": ["Bad Label"]},
        {"target_variable": "src"},
        {"source_key_alias": "id"},
    )
    for bad_patch in bad_patches:
        spec: dict[str, object] = dict(_base_spec())
        spec.update(bad_patch)
        invalid_nb = NativeQueryBuilder()
        with pytest.raises(VoyagerError) as invalid_exc:
            getattr(invalid_nb, method_name)(spec)
        assert invalid_exc.value.code == "INVALID_CLAUSE"

    # Wrong types for optional fields must raise TypeError, not silently become None.
    type_err_spec: dict[str, object] = dict(_base_spec())
    type_err_spec["target_element_id_alias"] = 123
    with pytest.raises(TypeError):
        getattr(NativeQueryBuilder(), method_name)(type_err_spec)

    # Unknown keys (e.g. typo 'edge_column' or non-string key) -> INVALID_SPEC
    for bad_extra in ({"edge_column": [("since", "s")]}, {123: "extra"}):
        extra_spec: dict[object, object] = dict(_base_spec())
        extra_spec.update(bad_extra)
        with pytest.raises(VoyagerError) as extra_exc:
            getattr(NativeQueryBuilder(), method_name)(extra_spec)
        assert extra_exc.value.code == "INVALID_SPEC"


class _SelectInProbePerson(Node):
    __labels__ = ["Person"]
    id: Mapped[str] = Field()


def test_pyo3_selectin_does_not_intercept_user_function_calls() -> None:
    p = _SelectInProbePerson.alias("p")
    all_dialects = ("cypher", "cypher_25", "falkordb", "age", "iso_gql", "sql_pgq", "duck_pgq")

    for fn_name in ("__voyager_selectin_element_id", "__voyager_selectin_labels"):
        # 1. Fluent fn.<name> and fn.call(<name>, ...)
        q_fluent = (
            Query()
            .match(p)
            .return_(
                p.id.as_("id"),
                getattr(fn, fn_name)(p).as_("c1"),
                fn.call(fn_name, p).as_("c2"),
            )
        )
        for dialect in all_dialects:
            compiled = q_fluent.compile(dialect=dialect, graph_name=_graph_name(dialect))
            assert compiled.statement.count(fn_name) == 2
            assert [c.name for c in compiled.columns] == ["id", "c1", "c2"]

        # Sole projection in RETURN must not be dropped or raise EmissionError
        q_sole = Query().match(p).return_(fn.call(fn_name, p).as_("only_col"))
        for dialect in all_dialects:
            compiled = q_sole.compile(dialect=dialect, graph_name=_graph_name(dialect))
            assert fn_name in compiled.statement
            assert [c.name for c in compiled.columns] == ["only_col"]

        # 2. PyO3 AstExpr.function
        nb = NativeQueryBuilder()
        nb.match()
        nb.node("p", ["Person"])
        nb.return_()
        nb.select_expr(AstExpr.function(fn_name, [AstExpr.ident("p")]), "ast_col")
        for dialect in all_dialects:
            compiled = nb.compile(dialect=dialect, graph_name=_graph_name(dialect))
            assert fn_name in compiled["statement"]
            assert [c["name"] for c in compiled["columns"]] == ["ast_col"]

        # 3. Query Spec JSON ["fn", ...]
        spec: dict[str, object] = {
            "spec_version": 1,
            "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
            "projections": [["expr", ["fn", fn_name, [["ident", "p"]]], "spec_col"]],
        }
        for dialect in all_dialects:
            compiled = compile_query_from_spec(
                spec, dialect=dialect, graph_name=_graph_name(dialect)
            )
            assert fn_name in compiled["statement"]
            assert [c["name"] for c in compiled["columns"]] == ["spec_col"]

    # WHERE clause must also remain untouched
    q_where = (
        Query()
        .match(p)
        .where(fn.__voyager_selectin_element_id(ident("p")) == "abc")
        .return_(p.id.as_("id"))
    )
    for dialect in all_dialects:
        compiled = q_where.compile(dialect=dialect, graph_name=_graph_name(dialect))
        assert "__voyager_selectin_element_id" in compiled.statement


def test_pyo3_selectin_rejects_omitted_metadata_in_order_by_and_union() -> None:
    nb = NativeQueryBuilder()
    nb.selectin_relationship(_base_spec())
    nb.order_by_expr(AstExpr.ident("__voyager_dst_eid"), True)

    for dialect in ("cypher", "cypher_25", "falkordb", "age"):
        compiled = nb.compile(dialect=dialect, graph_name=_graph_name(dialect))
        assert "ORDER BY" in compiled["statement"]
        assert "__voyager_dst_eid" in compiled["statement"]

    for dialect in ("iso_gql", "sql_pgq", "duck_pgq"):
        with pytest.raises(VoyagerError) as exc_info:
            nb.compile(dialect=dialect, graph_name=_graph_name(dialect))
        assert exc_info.value.code == "INVALID_CLAUSE"

    nb_left = NativeQueryBuilder()
    nb_left.selectin_relationship(_base_spec())
    nb_right = NativeQueryBuilder()
    nb_right.selectin_relationship(_base_spec())
    nb_left.union_all(nb_right)
    nb_left.order_by_expr(AstExpr.ident("__voyager_dst_eid"), True)
    for dialect in ("iso_gql", "sql_pgq", "duck_pgq"):
        with pytest.raises(VoyagerError) as union_exc:
            nb_left.compile(dialect=dialect, graph_name=_graph_name(dialect))
        assert union_exc.value.code == "INVALID_CLAUSE"

    nb_ok_left = NativeQueryBuilder()
    nb_ok_left.selectin_relationship(_base_spec())
    nb_ok_right = NativeQueryBuilder()
    nb_ok_right.selectin_relationship(_base_spec())
    nb_ok_left.union_all(nb_ok_right)
    nb_ok_left.order_by_expr(AstExpr.ident("id"), True)
    for dialect in ("iso_gql", "sql_pgq", "duck_pgq"):
        compiled = nb_ok_left.compile(dialect=dialect, graph_name=_graph_name(dialect))
        assert "__voyager_dst_eid" not in compiled["statement"]
        assert [c["name"] for c in compiled["columns"]] == [
            "__voyager_src_key",
            "id",
            "name",
            "age",
            "__voyager_rel_since",
        ]


def test_pyo3_selectin_multilabel_source_and_empty_labels() -> None:
    nb_multi_src = NativeQueryBuilder()
    nb_multi_src.selectin_relationship(
        {
            "source_variable": "src",
            "source_labels": ["Person", "Employee"],
            "source_key": "id",
            "source_key_alias": "__voyager_src_key",
            "keys_param": "keys",
            "rel_type": "KNOWS",
            "direction": "outgoing",
            "rel_variable": "rel",
            "target_variable": "dst",
            "target_labels": ["Person"],
            "target_columns": [("id", "id")],
        }
    )
    assert "(src:Person:Employee)" in nb_multi_src.compile(dialect="cypher")["statement"]
    assert "(src:Person&Employee)" in nb_multi_src.compile(dialect="iso_gql")["statement"]
    for dialect in ("age", "sql_pgq", "duck_pgq"):
        with pytest.raises(VoyagerError) as exc_info:
            nb_multi_src.compile(dialect=dialect, graph_name=_graph_name(dialect))
        assert exc_info.value.code == "UNSUPPORTED_FEATURE"

    nb_empty = NativeQueryBuilder()
    nb_empty.selectin_relationship(
        {
            "source_variable": "src",
            "source_labels": [],
            "source_key": "id",
            "source_key_alias": "__voyager_src_key",
            "keys_param": "keys",
            "rel_type": "KNOWS",
            "direction": "outgoing",
            "rel_variable": "rel",
            "target_variable": "dst",
            "target_labels": [],
            "target_columns": [("id", "id")],
        }
    )
    for dialect in ("cypher", "cypher_25", "falkordb", "iso_gql", "age"):
        assert (
            "(src)-[rel:KNOWS]->(dst)"
            in nb_empty.compile(dialect=dialect, graph_name=_graph_name(dialect))["statement"]
        )
    for dialect in ("sql_pgq", "duck_pgq"):
        assert (
            '("src") -["rel" IS "KNOWS"]-> ("dst")'
            in nb_empty.compile(dialect=dialect, graph_name="g")["statement"]
        )


def test_pyo3_selectin_spec_export_refusal_and_clean_roundtrip() -> None:
    nb = NativeQueryBuilder()
    nb.selectin_relationship(_base_spec())
    with pytest.raises(VoyagerError) as exc_info:
        nb.to_spec_dict()
    assert exc_info.value.code == "UNSUPPORTED_FEATURE"

    # Passing the native builder through compile_query_from_spec (as a nested subquery)
    # also calls to_spec_dict().
    spec_with_sub: dict[str, object] = {
        "matches": [{"paths": [[["node", "seed", ["Seed"]]]]}],
        "where": [("exists", nb)],
        "projections": [["field", "seed", "id", "id"]],
    }
    with pytest.raises(VoyagerError) as spec_exc:
        compile_query_from_spec(spec_with_sub, "cypher")
    assert spec_exc.value.code == "UNSUPPORTED_FEATURE"

    # A Query wrapping a selectin builder refuses both to_spec_dict() and to_json().
    q_selectin = Query()
    q_selectin._native = nb
    with pytest.raises(VoyagerError) as q_direct_exc:
        q_selectin.to_spec_dict()
    assert q_direct_exc.value.code == "UNSUPPORTED_FEATURE"
    with pytest.raises(VoyagerError) as q_direct_json_exc:
        q_selectin.to_json()
    assert q_direct_json_exc.value.code == "UNSUPPORTED_FEATURE"

    q_outer = Query.match("Seed", variable="seed").call_subquery(q_selectin).return_(ident("id"))
    with pytest.raises(VoyagerError) as q_dict_exc:
        q_outer.to_spec_dict()
    assert q_dict_exc.value.code == "UNSUPPORTED_FEATURE"
    with pytest.raises(VoyagerError) as q_json_exc:
        q_outer.to_json()
    assert q_json_exc.value.code == "UNSUPPORTED_FEATURE"

    # Metadata-free selectin_relationship round-trips byte-identically across all 7 dialects.
    nb_clean = NativeQueryBuilder()
    nb_clean.selectin_relationship(
        {
            "source_variable": "src",
            "source_labels": ["Person"],
            "source_key": "id",
            "source_key_alias": "__voyager_src_key",
            "keys_param": "keys",
            "rel_type": "KNOWS",
            "direction": "outgoing",
            "rel_variable": "rel",
            "target_variable": "dst",
            "target_labels": ["Person"],
            "target_columns": [("id", "id"), ("name", "name"), ("age", "age")],
            "edge_columns": [("since", "__voyager_rel_since")],
        }
    )
    exported = nb_clean.to_spec_dict()
    for dialect in (
        "cypher",
        "cypher_25",
        "falkordb",
        "age",
        "iso_gql",
        "sql_pgq",
        "duck_pgq",
    ):
        direct = nb_clean.compile(dialect=dialect, graph_name=_graph_name(dialect), optimize=False)
        from_spec = compile_query_from_spec(
            exported, dialect=dialect, graph_name=_graph_name(dialect), optimize=False
        )
        assert from_spec["statement"] == direct["statement"]
        assert from_spec["parameters"] == direct["parameters"]
        assert from_spec["columns"] == direct["columns"]


def _plain_matching_selectin_builder() -> NativeQueryBuilder:
    plain = NativeQueryBuilder()
    plain.match()
    plain.node("src", ["Person"])
    plain.to(["KNOWS"], "rel")
    plain.node("dst", ["Person"])
    plain.return_()
    plain.field("src", "id", "__voyager_src_key")
    plain.field("dst", "id", "id")
    plain.field("dst", "name", "name")
    plain.field("dst", "age", "age")
    plain.field("rel", "since", "__voyager_rel_since")
    plain.field("dst", "eid", "__voyager_dst_eid")
    plain.field("dst", "lbls", "__voyager_dst_labels")
    plain.field("rel", "reid", "__voyager_rel_eid")
    return plain


def test_pyo3_selectin_mixed_union_and_call_subquery_parity() -> None:
    for selectin_first in (True, False):
        for with_meta_order in (False, True):
            nb_selectin = NativeQueryBuilder()
            nb_selectin.selectin_relationship(_base_spec())
            nb_plain = _plain_matching_selectin_builder()

            if selectin_first:
                nb_selectin.union_all(nb_plain)
                nb_union = nb_selectin
            else:
                nb_plain.union_all(nb_selectin)
                nb_union = nb_plain

            if with_meta_order:
                nb_union.order_by_expr(AstExpr.ident("__voyager_dst_eid"), True)

            for dialect in ("cypher", "cypher_25", "falkordb", "age"):
                if with_meta_order and dialect in ("cypher", "falkordb"):
                    with pytest.raises(VoyagerError) as unsup_union_exc:
                        nb_union.compile(dialect=dialect, graph_name=_graph_name(dialect))
                    assert unsup_union_exc.value.code == "UNSUPPORTED_FEATURE"
                    continue
                compiled = nb_union.compile(dialect=dialect, graph_name=_graph_name(dialect))
                assert [c["name"] for c in compiled["columns"]][-3:] == [
                    "__voyager_dst_eid",
                    "__voyager_dst_labels",
                    "__voyager_rel_eid",
                ]

            for dialect in ("iso_gql", "sql_pgq", "duck_pgq"):
                with pytest.raises(VoyagerError) as exc_info:
                    nb_union.compile(dialect=dialect, graph_name=_graph_name(dialect))
                assert exc_info.value.code == "INVALID_CLAUSE"

    # CALL { selectin } RETURN metadata alias vs scalar alias across all 7 dialects.
    for select_meta in (True, False):
        nb_sub = NativeQueryBuilder()
        nb_sub.selectin_relationship(_base_spec())
        nb_outer = NativeQueryBuilder()
        nb_outer.match()
        nb_outer.node("seed", ["Seed"])
        nb_outer.call_subquery(nb_sub, [])
        nb_outer.return_()
        nb_outer.select_expr(AstExpr.ident("id"), None)
        if select_meta:
            nb_outer.select_expr(AstExpr.ident("__voyager_dst_eid"), None)

        for dialect in ("cypher", "cypher_25", "falkordb"):
            compiled = nb_outer.compile(dialect=dialect, graph_name=_graph_name(dialect))
            if select_meta:
                assert "__voyager_dst_eid" in compiled["statement"]

        for dialect in ("age", "sql_pgq", "duck_pgq"):
            with pytest.raises(VoyagerError) as unsup_exc:
                nb_outer.compile(dialect=dialect, graph_name=_graph_name(dialect))
            assert unsup_exc.value.code == "UNSUPPORTED_FEATURE"

        if select_meta:
            with pytest.raises(VoyagerError) as iso_exc:
                nb_outer.compile(dialect="iso_gql", graph_name="g")
            assert iso_exc.value.code == "INVALID_CLAUSE"
        else:
            compiled = nb_outer.compile(dialect="iso_gql", graph_name="g")
            assert "__voyager_dst_eid" not in compiled["statement"]
            assert "elementId(" not in compiled["statement"]


def _build_compiled_selectin(
    *,
    dialect: str,
    direction: DirectionStr,
    label: str,
    rel_type: str,
    graph_name: str | None = None,
) -> tuple[str, dict[str, object]]:
    nb = NativeQueryBuilder()
    nb.selectin_relationship(
        {
            "source_variable": "src",
            "source_labels": [label],
            "source_key": "id",
            "source_key_alias": "__voyager_src_key",
            "keys_param": "keys",
            "rel_type": rel_type,
            "direction": direction,
            "rel_variable": "rel",
            "target_variable": "dst",
            "target_labels": [label],
            "target_columns": [("id", "id"), ("name", "name"), ("age", "age")],
            "edge_columns": [("since", "__voyager_rel_since")],
            "target_element_id_alias": "__voyager_dst_eid",
            "target_labels_alias": "__voyager_dst_labels",
            "edge_element_id_alias": "__voyager_rel_eid",
        }
    )
    compiled = nb.compile(dialect=dialect, graph_name=graph_name)
    return compiled["statement"], dict(compiled["parameters"])


def _build_compiled_lazy_navigation(
    *,
    dialect: str,
    direction: str,
    label: str,
    rel_type: str,
    source_id: str,
    graph_name: str | None = None,
) -> tuple[str, dict[str, object]]:
    nb = NativeQueryBuilder()
    nb.navigate_relationship(
        {
            "source": "src",
            "source_labels": [label],
            "source_key": "id",
            "source_key_value": source_id,
            "rel_type": rel_type,
            "direction": direction,
            "rel_variable": "rel",
            "target": "dst",
            "target_labels": [label],
        }
    )
    nb.return_()
    nb.field("dst", "id", "id")
    nb.field("dst", "name", "name")
    nb.field("dst", "age", "age")
    nb.field("rel", "since", "__voyager_rel_since")
    compiled = nb.compile(dialect=dialect, graph_name=graph_name)
    return compiled["statement"], dict(compiled["parameters"])


def _assert_live_selectin_parity(
    session: Session,
    *,
    dialect: str,
    label: str,
    rel_type: str,
    expect_metadata: bool,
    decode_age: bool = False,
    graph_name: str | None = None,
) -> None:
    keys = ["a1", "b1", "c1", "d1"]
    directions: tuple[DirectionStr, ...] = ("outgoing", "incoming", "undirected")
    for direction in directions:
        selectin_stmt, selectin_base_params = _build_compiled_selectin(
            dialect=dialect,
            direction=direction,
            label=label,
            rel_type=rel_type,
            graph_name=graph_name,
        )
        rows = session.execute(
            CompiledQuery(
                statement=selectin_stmt,
                parameters=selectin_base_params,
                dialect=dialect,
            ),
            {"keys": keys},
        ).all()

        grouped: dict[str, list[tuple[str, str, int, int]]] = {k: [] for k in keys}
        for row in rows:
            src_key = str(
                _decode_age(row["__voyager_src_key"]) if decode_age else row["__voyager_src_key"]
            )
            dst_id = str(_decode_age(row["id"]) if decode_age else row["id"])
            dst_name = str(_decode_age(row["name"]) if decode_age else row["name"])
            dst_age = int(str(_decode_age(row["age"]) if decode_age else row["age"]))
            rel_since = int(
                str(
                    _decode_age(row["__voyager_rel_since"])
                    if decode_age
                    else row["__voyager_rel_since"]
                )
            )
            grouped[src_key].append((dst_id, dst_name, dst_age, rel_since))

            if expect_metadata:
                assert "__voyager_dst_eid" in row
                assert "__voyager_dst_labels" in row
                assert "__voyager_rel_eid" in row
                dst_eid = (
                    _decode_age(row["__voyager_dst_eid"])
                    if decode_age
                    else row["__voyager_dst_eid"]
                )
                dst_labels = (
                    _decode_age(row["__voyager_dst_labels"])
                    if decode_age
                    else row["__voyager_dst_labels"]
                )
                rel_eid = (
                    _decode_age(row["__voyager_rel_eid"])
                    if decode_age
                    else row["__voyager_rel_eid"]
                )
                assert dst_eid is not None
                assert rel_eid is not None
                assert isinstance(dst_labels, (list, tuple)) and label in dst_labels
            else:
                assert "__voyager_dst_eid" not in row
                assert "__voyager_dst_labels" not in row
                assert "__voyager_rel_eid" not in row

        for src_id in keys:
            lazy_stmt, lazy_params = _build_compiled_lazy_navigation(
                dialect=dialect,
                direction=direction,
                label=label,
                rel_type=rel_type,
                source_id=src_id,
                graph_name=graph_name,
            )
            lazy_rows = session.execute(
                CompiledQuery(
                    statement=lazy_stmt,
                    parameters=lazy_params,
                    dialect=dialect,
                )
            ).all()
            expected = sorted(
                (
                    str(_decode_age(r["id"]) if decode_age else r["id"]),
                    str(_decode_age(r["name"]) if decode_age else r["name"]),
                    int(str(_decode_age(r["age"]) if decode_age else r["age"])),
                    int(
                        str(
                            _decode_age(r["__voyager_rel_since"])
                            if decode_age
                            else r["__voyager_rel_since"]
                        )
                    ),
                )
                for r in lazy_rows
            )
            assert sorted(grouped[src_id]) == expected, (
                f"mismatch on dialect={dialect} direction={direction} src={src_id}: "
                f"{grouped[src_id]} != {expected}"
            )


def _seed_cypher_fixture(session: Session, label: str, rel_type: str) -> None:
    session.execute(f"MATCH (n:{label}) DETACH DELETE n")
    session.execute(
        f"CREATE (a:{label} {{id: 'a1', name: 'Alice', age: 30}}), "
        f"(b:{label} {{id: 'b1', name: 'Bob', age: 25}}), "
        f"(c:{label} {{id: 'c1', name: 'Carol', age: 28}}), "
        f"(d:{label} {{id: 'd1', name: 'Dave', age: 40}}), "
        f"(a)-[:{rel_type} {{since: 2020}}]->(b), "
        f"(a)-[:{rel_type} {{since: 2024}}]->(c), "
        f"(b)-[:{rel_type} {{since: 2022}}]->(c)"
    )


@pytest.mark.live
@pytest.mark.parametrize(
    ("name", "port", "uri", "dialect"),
    [
        ("Neo4j 5.26", NEO4J_5_PORT, f"bolt://neo4j:{PW}@{HOST}:{NEO4J_5_PORT}", "cypher"),
        ("Neo4j 2026.04", NEO4J_2026_PORT, f"bolt://neo4j:{PW}@{HOST}:{NEO4J_2026_PORT}", "cypher"),
        (
            "Neo4j 2026.04 (cypher_25)",
            NEO4J_2026_PORT,
            f"bolt://neo4j:{PW}@{HOST}:{NEO4J_2026_PORT}",
            "cypher_25",
        ),
        ("Memgraph", MEMGRAPH_PORT, f"bolt://{HOST}:{MEMGRAPH_PORT}", "cypher"),
    ],
)
def test_live_bolt_selectin_parity(name: str, port: int, uri: str, dialect: str) -> None:
    _skip_or_fail(port, name)
    suffix = uuid.uuid4().hex[:8]
    label = f"{PREFIX}Person_{suffix}"
    rel_type = f"{PREFIX}KNOWS_{suffix}"
    session = Session(uri, dialect=dialect, pool_size=1)
    try:
        _seed_cypher_fixture(session, label, rel_type)
        _assert_live_selectin_parity(
            session,
            dialect=dialect,
            label=label,
            rel_type=rel_type,
            expect_metadata=True,
        )
    finally:
        try:
            session.execute(f"MATCH (n:{label}) DETACH DELETE n")
        finally:
            session.close()


@pytest.mark.live
def test_live_falkordb_selectin_parity() -> None:
    _skip_or_fail(FALKORDB_PORT, "FalkorDB")
    redis = pytest.importorskip("redis")
    suffix = uuid.uuid4().hex[:8]
    graph = f"{PREFIX}fb_{suffix}"
    label = f"{PREFIX}Person_{suffix}"
    rel_type = f"{PREFIX}KNOWS_{suffix}"
    client = redis.Redis(host=HOST, port=FALKORDB_PORT, decode_responses=True)
    session = Session(f"falkordb://{HOST}:{FALKORDB_PORT}/{graph}", pool_size=1)
    try:
        _seed_cypher_fixture(session, label, rel_type)
        _assert_live_selectin_parity(
            session,
            dialect="falkordb",
            label=label,
            rel_type=rel_type,
            expect_metadata=True,
        )
    finally:
        session.close()
        client.delete(graph)
        client.close()


@pytest.mark.live
def test_live_age_selectin_parity() -> None:
    _skip_or_fail(AGE_PORT, "Apache AGE")
    psycopg = pytest.importorskip("psycopg")
    suffix = uuid.uuid4().hex[:8]
    graph = f"{PREFIX}age_{suffix}"
    label = f"{PREFIX}Person_{suffix}"
    rel_type = f"{PREFIX}KNOWS_{suffix}"
    uri = f"postgresql://postgres:{PW}@{HOST}:{AGE_PORT}/voyager_graph"
    raw = psycopg.connect(uri, autocommit=True, connect_timeout=3)
    try:
        with raw.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph,))
            cur.execute(
                f"SELECT * FROM ag_catalog.cypher('{graph}', $$ "
                f"CREATE (a:{label} {{id: 'a1', name: 'Alice', age: 30}}), "
                f"(b:{label} {{id: 'b1', name: 'Bob', age: 25}}), "
                f"(c:{label} {{id: 'c1', name: 'Carol', age: 28}}), "
                f"(d:{label} {{id: 'd1', name: 'Dave', age: 40}}), "
                f"(a)-[:{rel_type} {{since: 2020}}]->(b), "
                f"(a)-[:{rel_type} {{since: 2024}}]->(c), "
                f"(b)-[:{rel_type} {{since: 2022}}]->(c) $$) AS (res agtype);"
            )
        session = Session(bridge=create_bridge(uri), dialect="age", graph_name=graph)
        try:
            _assert_live_selectin_parity(
                session,
                dialect="age",
                label=label,
                rel_type=rel_type,
                expect_metadata=True,
                decode_age=True,
                graph_name=graph,
            )
        finally:
            session.close()
    finally:
        with raw.cursor() as cur:
            cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph,))
        raw.close()


@pytest.mark.live
def test_live_pg19_selectin_parity() -> None:
    _skip_or_fail(PG19_PORT, "PostgreSQL 19")
    psycopg = pytest.importorskip("psycopg")
    suffix = uuid.uuid4().hex[:8]
    vtable = f"{PREFIX}person_{suffix}"
    etable = f"{PREFIX}knows_{suffix}"
    graph = f"{PREFIX}pg_{suffix}"
    label = f"{PREFIX}Person_{suffix}"
    rel_type = f"{PREFIX}KNOWS_{suffix}"
    uri = f"postgresql://postgres:{PW}@{HOST}:{PG19_PORT}/voyager_graph"
    conn = psycopg.connect(uri, autocommit=True, connect_timeout=3)
    try:
        with conn.cursor() as cur:
            cur.execute(f"CREATE TABLE {vtable} (id TEXT PRIMARY KEY, name TEXT, age INTEGER)")
            cur.execute(
                f"INSERT INTO {vtable} VALUES "
                "('a1', 'Alice', 30), ('b1', 'Bob', 25), ('c1', 'Carol', 28), ('d1', 'Dave', 40)"
            )
            cur.execute(
                f"CREATE TABLE {etable} ("
                "eid SERIAL PRIMARY KEY, "
                f"src_id TEXT REFERENCES {vtable}(id), "
                f"dst_id TEXT REFERENCES {vtable}(id), "
                "since INTEGER)"
            )
            cur.execute(
                f"INSERT INTO {etable} (src_id, dst_id, since) VALUES "
                "('a1', 'b1', 2020), ('a1', 'c1', 2024), ('b1', 'c1', 2022)"
            )
            cur.execute(
                f"CREATE PROPERTY GRAPH {graph} "
                f'VERTEX TABLES ({vtable} KEY (id) LABEL "{label}" PROPERTIES (id, name, age)) '
                f"EDGE TABLES ({etable} KEY (eid) "
                f"SOURCE KEY (src_id) REFERENCES {vtable} (id) "
                f"DESTINATION KEY (dst_id) REFERENCES {vtable} (id) "
                f'LABEL "{rel_type}" PROPERTIES (since))'
            )
        session = Session(uri, dialect="sql_pgq", backend="native", graph_name=graph, pool_size=1)
        try:
            _assert_live_selectin_parity(
                session,
                dialect="sql_pgq",
                label=label,
                rel_type=rel_type,
                expect_metadata=False,
                graph_name=graph,
            )
        finally:
            session.close()
    finally:
        with conn.cursor() as cur:
            cur.execute(f"DROP PROPERTY GRAPH IF EXISTS {graph}")
            cur.execute(f"DROP TABLE IF EXISTS {etable}")
            cur.execute(f"DROP TABLE IF EXISTS {vtable}")
        conn.close()


@pytest.mark.live
def test_live_duckpgq_selectin_parity() -> None:
    duckdb = pytest.importorskip("duckdb")
    con = duckdb.connect(":memory:", config={"allow_unsigned_extensions": "true"})
    try:
        con.execute("LOAD duckpgq;")
        con.execute("SET active_grammar_extensions = ['duckpgq'];")
    except Exception as exc:
        con.close()
        message = f"DuckPGQ extension is not available: {exc}"
        if os.environ.get("VOYAGER_LIVE_REQUIRED") == "1":
            pytest.fail(message)
        pytest.skip(message)

    suffix = uuid.uuid4().hex[:8]
    vtable = f"{PREFIX}duck_person_{suffix}"
    etable = f"{PREFIX}duck_knows_{suffix}"
    graph = f"{PREFIX}duck_{suffix}"
    label = f"{PREFIX}Person_{suffix}"
    rel_type = f"{PREFIX}KNOWS_{suffix}"
    try:
        con.execute(f"CREATE TABLE {vtable} (id VARCHAR PRIMARY KEY, name VARCHAR, age INTEGER)")
        con.execute(
            f"INSERT INTO {vtable} VALUES "
            "('a1', 'Alice', 30), ('b1', 'Bob', 25), ('c1', 'Carol', 28), ('d1', 'Dave', 40)"
        )
        con.execute(
            f"CREATE TABLE {etable} (eid INTEGER PRIMARY KEY, src_id VARCHAR, dst_id VARCHAR, since INTEGER)"
        )
        con.execute(
            f"INSERT INTO {etable} VALUES "
            "(1, 'a1', 'b1', 2020), (2, 'a1', 'c1', 2024), (3, 'b1', 'c1', 2022)"
        )
        con.execute(
            f"CREATE PROPERTY GRAPH {graph} "
            f'VERTEX TABLES ({vtable} LABEL "{label}") '
            f"EDGE TABLES ({etable} "
            f"SOURCE KEY (src_id) REFERENCES {vtable} (id) "
            f"DESTINATION KEY (dst_id) REFERENCES {vtable} (id) "
            f'LABEL "{rel_type}")'
        )
        session = Session(bridge=DuckDbBridge(con), dialect="duck_pgq", graph_name=graph)
        try:
            _assert_live_selectin_parity(
                session,
                dialect="duck_pgq",
                label=label,
                rel_type=rel_type,
                expect_metadata=False,
                graph_name=graph,
            )
        finally:
            session.close()
    finally:
        con.close()
