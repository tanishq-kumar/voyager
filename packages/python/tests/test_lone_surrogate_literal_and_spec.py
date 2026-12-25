"""Lone surrogates in fluent literals and Query Spec documents are refused."""

from __future__ import annotations

from collections import UserDict, UserList
from collections.abc import Callable, Iterator, Mapping, Sequence
from types import SimpleNamespace

import pytest
import voyager_ogm.expressions as expression_module
from voyager_ogm import (
    Query,
    SchemaRegistry,
    VoyagerInputValueError,
    compile_query_from_spec,
    fn,
    ident,
    label,
    lit,
    map_,
    param,
    prop,
)
from voyager_ogm._voyager_rs import (
    AstExpr,
    NativeQueryBuilder,
    compile_bulk_create,
    emit_cypher_node_ddl,
    emit_cypher_rel_ddl,
)
from voyager_ogm.models import BoundField, PredicateExpr

SURROGATE = "\ud800"
NON_BMP = "\U0001f600"


_SurrogateNode = SimpleNamespace(
    __name__=SURROGATE,
    __labels__=["N"],
    _schema_fields={SURROGATE: {"type": "str"}},
)
_SurrogateRelationship = SimpleNamespace(
    __name__=SURROGATE,
    __type__="R",
    _schema_fields={SURROGATE: {"type": "str"}},
)


def _projection(value: object) -> dict:
    return {
        "spec_version": 1,
        "projections": [["expr", ["lit", value], "v"]],
    }


@pytest.mark.parametrize(
    "value",
    [
        "\ud800",
        ["\udfff"],
        {"\ud800": 1},
        {"nested-\udfff": 2},
    ],
)
def test_fluent_literal_lone_surrogate_raises_invalid_input(value: object) -> None:
    with pytest.raises(VoyagerInputValueError) as exc_info:
        Query().return_(v=lit(value))
    assert exc_info.value.code == "INVALID_INPUT"
    message = str(exc_info.value)
    assert "surrogate" in message.lower()
    assert "Parameter" not in message


@pytest.mark.parametrize(
    "spec",
    [
        _projection("\ud800"),
        _projection(["\udfff"]),
        _projection({"\ud800": 1}),
        {
            "spec_version": 1,
            "projections": [["expr", ["lit", 1], "\ud800"]],
        },
    ],
)
def test_query_spec_lone_surrogate_raises_invalid_input(spec: dict) -> None:
    with pytest.raises(VoyagerInputValueError) as exc_info:
        compile_query_from_spec(spec, "cypher")
    assert exc_info.value.code == "INVALID_INPUT"
    assert "surrogate" in str(exc_info.value).lower()


ENTRY_POINTS: list[tuple[str, Callable[[], object]]] = [
    ("prop property spec", lambda: prop("n", SURROGATE).to_spec()),
    ("prop variable spec", lambda: prop(SURROGATE, "n").to_spec()),
    ("ident spec", lambda: ident(SURROGATE).to_spec()),
    ("param spec", lambda: param(SURROGATE).to_spec()),
    ("fn.call spec", lambda: fn.call(SURROGATE, lit(1)).to_spec()),
    ("map key spec", lambda: map_({SURROGATE: 1}).to_spec()),
    ("label expr spec", lambda: label(SURROGATE).to_spec()),
    (
        "label expr node compile",
        lambda: Query().node("n", labels=label(SURROGATE)).compile("cypher"),
    ),
    ("alias spec", lambda: prop("n", "x").as_(SURROGATE).to_spec()),
    (
        "compile prop property",
        lambda: Query().match_node("n").return_(v=prop("n", SURROGATE)).compile("cypher"),
    ),
    (
        "compile prop variable",
        lambda: Query().return_(v=prop(SURROGATE, "n")).compile("cypher"),
    ),
    ("compile ident", lambda: Query().return_(v=ident(SURROGATE)).compile("cypher")),
    ("compile param", lambda: Query().return_(v=param(SURROGATE)).compile("cypher")),
    (
        "compile fn.call",
        lambda: Query().return_(v=fn.call(SURROGATE, lit(1))).compile("cypher"),
    ),
    (
        "compile map key",
        lambda: Query().return_(v=map_({SURROGATE: 1})).compile("cypher"),
    ),
    (
        "query node labels",
        lambda: Query().match_node("n", labels=[SURROGATE]).compile("cypher"),
    ),
    (
        "query match_node labels",
        lambda: Query().match_node(labels=[SURROGATE]).compile("cypher"),
    ),
    (
        "query node variable",
        lambda: Query().node(SURROGATE).compile("cypher"),
    ),
    (
        "query kwargs alias",
        lambda: Query().match_node("n").return_(**{SURROGATE: prop("n", "x")}).compile("cypher"),
    ),
    ("query procedure", lambda: Query().call(SURROGATE).compile("cypher")),
    ("query unwind alias", lambda: Query().unwind("batch", SURROGATE).compile("cypher")),
    ("ast prop", lambda: AstExpr.prop(SURROGATE, "prop")),
    ("ast ident", lambda: AstExpr.ident(SURROGATE)),
    ("ast label", lambda: AstExpr.label(SURROGATE, ["N"])),
    ("ast function", lambda: AstExpr.function(SURROGATE, [])),
    ("ast literal", lambda: AstExpr.literal(SURROGATE)),
    (
        "schema node field key",
        lambda: SchemaRegistry().register_node("N", ["N"], {SURROGATE: {"type": "str"}}),
    ),
    (
        "schema node name",
        lambda: SchemaRegistry().register_node(SURROGATE, ["N"], {}),
    ),
    (
        "schema node label",
        lambda: SchemaRegistry().register_node("N", [SURROGATE], {}),
    ),
    (
        "schema node primary key",
        lambda: SchemaRegistry().register_node(
            "N", ["N"], {"id": {"type": "int", "primary_key": True}}, primary_key=SURROGATE
        ),
    ),
    (
        "schema node dict field key",
        lambda: SchemaRegistry().register_node_schema(
            {"name": "N", "labels": ["N"], "fields": {SURROGATE: {"type": "str"}}}
        ),
    ),
    (
        "schema node dict name",
        lambda: SchemaRegistry().register_node_schema(
            {"name": SURROGATE, "labels": ["N"], "fields": {}}
        ),
    ),
    (
        "schema node dict label",
        lambda: SchemaRegistry().register_node_schema(
            {"name": "N", "labels": [SURROGATE], "fields": {}}
        ),
    ),
    (
        "schema relationship field key",
        lambda: SchemaRegistry().register_relationship(
            "R", "R", fields={SURROGATE: {"type": "str"}}
        ),
    ),
    (
        "schema relationship name",
        lambda: SchemaRegistry().register_relationship(SURROGATE, "R", fields={}),
    ),
    (
        "schema relationship type",
        lambda: SchemaRegistry().register_relationship("R", SURROGATE, fields={}),
    ),
    (
        "schema relationship source label",
        lambda: SchemaRegistry().register_relationship(
            "R", "R", source_labels=[SURROGATE], fields={}
        ),
    ),
    (
        "schema relationship dict field key",
        lambda: SchemaRegistry().register_relationship_schema(
            {"name": "R", "type_name": "R", "fields": {SURROGATE: {"type": "str"}}}
        ),
    ),
    (
        "schema relationship dict name",
        lambda: SchemaRegistry().register_relationship_schema(
            {"name": SURROGATE, "type_name": "R", "fields": {}}
        ),
    ),
    (
        "schema relationship dict type",
        lambda: SchemaRegistry().register_relationship_schema(
            {"name": "R", "type_name": SURROGATE, "fields": {}}
        ),
    ),
    (
        "schema relationship dict source label",
        lambda: SchemaRegistry().register_relationship_schema(
            {"name": "R", "type_name": "R", "source_labels": [SURROGATE], "fields": {}}
        ),
    ),
    (
        "emit node schema field key",
        lambda: emit_cypher_node_ddl(
            {"name": "N", "labels": ["N"], "fields": {SURROGATE: {"type": "str"}}}
        ),
    ),
    (
        "emit relationship schema field key",
        lambda: emit_cypher_rel_ddl(
            {"name": "R", "type_name": "R", "fields": {SURROGATE: {"type": "str"}}}
        ),
    ),
    ("emit node class name", lambda: emit_cypher_node_ddl(_SurrogateNode)),
    (
        "emit relationship class field key",
        lambda: emit_cypher_rel_ddl(_SurrogateRelationship),
    ),
    ("schema get node name", lambda: SchemaRegistry().get_node(SURROGATE)),
    (
        "schema get relationship type",
        lambda: SchemaRegistry().get_relationship_by_type(SURROGATE),
    ),
    (
        "schema resolve signature label",
        lambda: SchemaRegistry().resolve_signature([SURROGATE]),
    ),
    ("lit to_spec", lambda: lit(SURROGATE).to_spec()),
    ("lit to_spec_dict", lambda: lit(SURROGATE).to_spec_dict()),
    ("lit nested key to_spec_dict", lambda: lit({SURROGATE: [1]}).to_spec_dict()),
    ("lit nested value to_spec_dict", lambda: lit({"k": [SURROGATE]}).to_spec_dict()),
    (
        "schema node identity name",
        lambda: SchemaRegistry().register_node_with_identity("m", SURROGATE, ["N"], {}),
    ),
    (
        "schema node identity label",
        lambda: SchemaRegistry().register_node_with_identity("m", "N", [SURROGATE], {}),
    ),
    (
        "schema relationship declarations model",
        lambda: SchemaRegistry().register_relationship_declarations(SURROGATE, []),
    ),
    (
        "schema relationship declaration name",
        lambda: SchemaRegistry().register_relationship_declarations(
            "m", [{"name": SURROGATE, "rel_type": "R", "target_model": "T"}]
        ),
    ),
    (
        "schema field index type",
        lambda: SchemaRegistry().register_node_schema(
            {
                "name": "N",
                "labels": ["N"],
                "fields": {"f": {"name": "f", "type": "str", "index_type": SURROGATE}},
            }
        ),
    ),
    (
        "schema fulltext object name",
        lambda: SchemaRegistry().register_node(
            "N",
            ["N"],
            {"id": {"type": "int"}},
            fulltext_indexes=[SimpleNamespace(name=SURROGATE, properties=["p"])],
        ),
    ),
    (
        "schema fulltext object analyzer",
        lambda: SchemaRegistry().register_node(
            "N",
            ["N"],
            {"id": {"type": "int"}},
            fulltext_indexes=[SimpleNamespace(name="idx", properties=["p"], analyzer=SURROGATE)],
        ),
    ),
    (
        "select expr tuple alias",
        lambda: NativeQueryBuilder().select_expr(("alias", ("lit", 1), SURROGATE), "v"),
    ),
    (
        "select expr tuple agg func",
        lambda: NativeQueryBuilder().select_expr(("agg", ("lit", 1), SURROGATE, "a"), "v"),
    ),
    (
        "relationship spec source",
        lambda: NativeQueryBuilder().navigate_relationship(
            {
                "source": SURROGATE,
                "source_labels": ["A"],
                "source_key": "id",
                "source_key_value": 1,
                "target": "b",
                "target_labels": ["B"],
                "direction": "outgoing",
                "rel_type": "R",
            }
        ),
    ),
    (
        "selectin spec source variable",
        lambda: NativeQueryBuilder().selectin_relationship(
            {
                "source_variable": SURROGATE,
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
            }
        ),
    ),
    (
        "selectin spec key",
        lambda: NativeQueryBuilder().selectin_relationship({SURROGATE: "x"}),
    ),
    (
        "bulk create labels",
        lambda: compile_bulk_create(labels=SURROGATE, properties=["p"]),
    ),
    (
        "bulk create properties",
        lambda: compile_bulk_create(labels=["L"], properties=[SURROGATE]),
    ),
    ("bound field target", lambda: BoundField(SURROGATE, "x").to_spec()),
    ("bound field target dict", lambda: BoundField(SURROGATE, "x").to_spec_dict()),
    ("bound field property", lambda: BoundField("n", SURROGATE).to_spec()),
    ("predicate target", lambda: PredicateExpr(SURROGATE, "x", "eq", 1).to_spec()),
    ("predicate property", lambda: PredicateExpr("n", SURROGATE, "eq", 1).to_spec()),
    (
        "binary operator",
        lambda: expression_module.BinaryExpr(lit(1), SURROGATE, lit(2)).to_spec(),
    ),
    (
        "binary operator to_spec_dict",
        lambda: expression_module.BinaryExpr(lit(1), SURROGATE, lit(2)).to_spec_dict(),
    ),
    ("unary operator", lambda: expression_module.UnaryExpr(SURROGATE, lit(1)).to_spec()),
    (
        "unary operator to_spec_dict",
        lambda: expression_module.UnaryExpr(SURROGATE, lit(1)).to_spec_dict(),
    ),
    (
        "malformed literal list",
        lambda: lit([SimpleNamespace(), SURROGATE]).to_spec(),
    ),
    (
        "malformed literal list to_spec_dict",
        lambda: lit([SimpleNamespace(), SURROGATE]).to_spec_dict(),
    ),
    (
        "malformed literal non-string key",
        lambda: lit({1: "x", "k": SURROGATE}).to_spec(),
    ),
    (
        "malformed literal non-string key to_spec_dict",
        lambda: lit({1: "x", "k": SURROGATE}).to_spec_dict(),
    ),
    (
        "mutated malformed literal dict",
        lambda: (lambda e: (e.value.__setitem__("k", SURROGATE), e.to_spec())[1])(lit({1: "x"})),
    ),
    (
        "mutated malformed literal dict to_spec_dict",
        lambda: (lambda e: (e.value.__setitem__("k", SURROGATE), e.to_spec_dict())[1])(
            lit({1: "x"})
        ),
    ),
    (
        "subquery kind",
        lambda: expression_module.SubqueryExpr(SURROGATE, Query()).to_spec(),
    ),
    (
        "subquery kind to_spec_dict",
        lambda: expression_module.SubqueryExpr(SURROGATE, Query()).to_spec_dict(),
    ),
    (
        "subquery raw string body",
        lambda: expression_module.SubqueryExpr("exists", SURROGATE).to_spec(),
    ),
    (
        "pattern comprehension path",
        lambda: expression_module.PatternCompExpr(SURROGATE, ident("x")).to_spec(),
    ),
    (
        "pattern comprehension path to_spec_dict",
        lambda: expression_module.PatternCompExpr(SURROGATE, ident("x")).to_spec_dict(),
    ),
    (
        "mutated literal value",
        lambda: (lambda e: (setattr(e, "value", SURROGATE), e.to_spec())[1])(lit("ok")),
    ),
    (
        "mutated literal list",
        lambda: (lambda e: (e.value.append(SURROGATE), e.to_spec())[1])(lit([])),
    ),
    (
        "mutated literal dict",
        lambda: (lambda e: (e.value.__setitem__("k", SURROGATE), e.to_spec())[1])(lit({})),
    ),
    (
        "mutated aggregation func",
        lambda: (lambda e: (setattr(e, "func", SURROGATE), e.to_spec())[1])(
            expression_module.AggregationExpr("n", "f", "count")
        ),
    ),
    ("lit set", lambda: lit({SURROGATE}).to_spec()),
    ("lit set to_spec_dict", lambda: lit({SURROGATE}).to_spec_dict()),
    ("lit frozenset", lambda: lit(frozenset({SURROGATE})).to_spec()),
    ("lit frozenset to_spec_dict", lambda: lit(frozenset({SURROGATE})).to_spec_dict()),
    ("lit list set", lambda: lit([{SURROGATE}]).to_spec()),
    ("lit list frozenset", lambda: lit([frozenset({SURROGATE})]).to_spec()),
    ("lit dict tuple key", lambda: lit({("a", SURROGATE): 1}).to_spec()),
    ("lit dict frozenset key", lambda: lit({frozenset({SURROGATE}): 1}).to_spec()),
    ("lit dict set value", lambda: lit({"k": {SURROGATE}}).to_spec()),
    ("lit user dict", lambda: lit(UserDict({"a": SURROGATE})).to_spec()),
    ("lit user dict to_spec_dict", lambda: lit(UserDict({"a": SURROGATE})).to_spec_dict()),
    ("lit user dict key", lambda: lit(UserDict({SURROGATE: 1})).to_spec()),
    ("lit user list", lambda: lit(UserList([SURROGATE])).to_spec()),
    ("lit user list to_spec_dict", lambda: lit(UserList([SURROGATE])).to_spec_dict()),
    ("lit list user dict", lambda: lit([UserDict({"a": SURROGATE})]).to_spec()),
    (
        "pattern path set",
        lambda: expression_module.PatternCompExpr([{SURROGATE}], ident("x")).to_spec(),
    ),
    (
        "pattern path tuple key",
        lambda: expression_module.PatternCompExpr({("a", SURROGATE): 1}, ident("x")).to_spec(),
    ),
    (
        "pattern path user dict",
        lambda: expression_module.PatternCompExpr(UserDict({"a": SURROGATE}), ident("x")).to_spec(),
    ),
    (
        "subquery raw set",
        lambda: expression_module.SubqueryExpr("exists", [{SURROGATE}]).to_spec(),
    ),
    (
        "subquery raw user dict",
        lambda: expression_module.SubqueryExpr("exists", UserDict({"a": SURROGATE})).to_spec(),
    ),
]


@pytest.mark.parametrize(
    ("name", "entry"),
    ENTRY_POINTS,
    ids=[name for name, _ in ENTRY_POINTS],
)
def test_every_fluent_and_schema_string_entry_point_refuses_surrogate(
    name: str, entry: Callable[[], object]
) -> None:
    with pytest.raises(VoyagerInputValueError) as exc_info:
        entry()
    assert getattr(exc_info.value, "code", None) == "INVALID_INPUT", name
    assert "surrogate" in str(exc_info.value).lower(), name


MIXED_MALFORMED_LISTS: list[tuple[str, Callable[[], object]]] = [
    (
        "fulltext object properties surrogate first",
        lambda: SchemaRegistry().register_node(
            "N",
            ["N"],
            {},
            fulltext_indexes=[SimpleNamespace(name="idx", properties=[SURROGATE, 7])],
        ),
    ),
    (
        "fulltext object properties surrogate last",
        lambda: SchemaRegistry().register_node(
            "N",
            ["N"],
            {},
            fulltext_indexes=[SimpleNamespace(name="idx", properties=[7, SURROGATE])],
        ),
    ),
    (
        "fulltext dict properties mixed",
        lambda: SchemaRegistry().register_node(
            "N",
            ["N"],
            {},
            fulltext_indexes=[{"name": "idx", "properties": ["p", SURROGATE, 7]}],
        ),
    ),
    (
        "relationship schema source labels mixed",
        lambda: SchemaRegistry().register_relationship_schema(
            {"name": "R", "type_name": "R", "source_labels": [SURROGATE, 7], "fields": {}}
        ),
    ),
    (
        "relationship schema target labels mixed",
        lambda: SchemaRegistry().register_relationship_schema(
            {"name": "R", "type_name": "R", "target_labels": [7, SURROGATE], "fields": {}}
        ),
    ),
    (
        "node class labels mixed",
        lambda: emit_cypher_node_ddl(
            SimpleNamespace(__name__="N", __labels__=[SURROGATE, 7], _schema_fields={})
        ),
    ),
    (
        "relationship class source labels mixed",
        lambda: emit_cypher_rel_ddl(
            SimpleNamespace(
                __name__="R", __type__="R", __source_labels__=[7, SURROGATE], _schema_fields={}
            )
        ),
    ),
]


@pytest.mark.parametrize(
    ("name", "entry"),
    MIXED_MALFORMED_LISTS,
    ids=[name for name, _ in MIXED_MALFORMED_LISTS],
)
def test_mixed_malformed_string_lists_reject_surrogates(
    name: str, entry: Callable[[], object]
) -> None:
    with pytest.raises(VoyagerInputValueError) as exc_info:
        entry()
    assert getattr(exc_info.value, "code", None) == "INVALID_INPUT", name
    assert "surrogate" in str(exc_info.value).lower(), name


def test_non_surrogate_malformed_literal_and_subquery_paths_keep_main_behaviour() -> None:
    malformed_list = [SimpleNamespace(), "ok"]
    assert lit(malformed_list).to_spec() == ("lit", malformed_list)
    assert lit(malformed_list).to_spec_dict()["expr"] == ("lit", malformed_list)
    malformed_dict = {1: "x"}
    assert lit(malformed_dict).to_spec() == ("lit", malformed_dict)
    assert lit(malformed_dict).to_spec_dict()["expr"] == ("lit", malformed_dict)
    assert expression_module.SubqueryExpr("exists", Query()).to_spec()[0] == "exists"
    assert expression_module.PatternCompExpr("p", ident("x")).to_spec()[1] == "p"


def test_non_surrogate_malformed_containers_keep_main_behaviour() -> None:
    containers: list[object] = [
        {"x"},
        frozenset({"x"}),
        [{"x"}],
        {("a", "x"): 1},
        {frozenset({"x"}): 1},
        UserDict({"a": "x"}),
        UserList(["x"]),
    ]
    for container in containers:
        assert lit(container).to_spec() == ("lit", container)
        assert lit(container).to_spec_dict()["expr"] == ("lit", container)
    path: list[object] = [{"x"}]
    assert expression_module.PatternCompExpr(path, ident("x")).to_spec()[1] is path
    raw: list[object] = [{"x"}]
    assert expression_module.SubqueryExpr("exists", raw).to_spec()[1] is raw


def _cyclic_list() -> list[object]:
    value: list[object] = []
    value.append(value)
    return value


def _cyclic_dict() -> dict[object, object]:
    value: dict[object, object] = {}
    value["k"] = value
    return value


def _deep_list(depth: int = 5000) -> object:
    value: object = "x"
    for _ in range(depth):
        value = [value]
    return value


def _deep_dict(depth: int = 5000) -> object:
    value: object = "x"
    for _ in range(depth):
        value = {"k": value}
    return value


CYCLE_AND_DEPTH_CONTAINERS: list[tuple[str, Callable[[], object]]] = [
    ("cyclic list", _cyclic_list),
    ("cyclic dict", _cyclic_dict),
    ("deep list", _deep_list),
    ("deep dict", _deep_dict),
]


@pytest.mark.parametrize(
    ("container_name", "container_factory"),
    CYCLE_AND_DEPTH_CONTAINERS,
    ids=[name for name, _ in CYCLE_AND_DEPTH_CONTAINERS],
)
@pytest.mark.parametrize("expression_kind", ["literal", "pattern comprehension", "subquery"])
def test_non_surrogate_cyclic_and_deep_containers_keep_main_outcomes(
    container_name: str, container_factory: Callable[[], object], expression_kind: str
) -> None:
    value = container_factory()
    if expression_kind == "literal":
        expression = lit(value)
    elif expression_kind == "pattern comprehension":
        expression = expression_module.PatternCompExpr(value, ident("x"))
    else:
        expression = expression_module.SubqueryExpr("exists", value)
    spec = expression.to_spec()
    assert spec[1] is value, container_name
    with pytest.raises(RecursionError):
        expression.to_spec_dict()


class _RaisingIterSequence(Sequence):
    def __len__(self) -> int:
        return 1

    def __getitem__(self, index: int) -> str:
        if index == 0:
            return "x"
        raise IndexError(index)

    def __iter__(self) -> Iterator[str]:
        raise RuntimeError("sequence iteration boom")


class _RaisingIterMapping(Mapping):
    def __len__(self) -> int:
        return 1

    def __iter__(self) -> Iterator[str]:
        raise RuntimeError("mapping iteration boom")

    def __getitem__(self, key: object) -> str:
        return "x"


class _CountingSequence(Sequence):
    iterations = 0

    def __len__(self) -> int:
        return 1

    def __getitem__(self, index: int) -> str:
        if index == 0:
            return "x"
        raise IndexError(index)

    def __iter__(self) -> Iterator[str]:
        type(self).iterations += 1
        yield "x"


class _CountingMapping(Mapping):
    iterations = 0

    def __len__(self) -> int:
        return 1

    def __iter__(self) -> Iterator[str]:
        type(self).iterations += 1
        return iter(["a"])

    def __getitem__(self, key: object) -> str:
        return "x"


def _literal_spec(value: object) -> tuple[str, object]:
    return lit(value).to_spec()


def _pattern_comp_spec(value: object) -> tuple[str, object, object, object]:
    return expression_module.PatternCompExpr(value, ident("x")).to_spec()


def _subquery_spec(value: object) -> tuple[str, object]:
    return expression_module.SubqueryExpr("exists", value).to_spec()


@pytest.mark.parametrize(
    ("build_spec", "raw_index"),
    [
        (_literal_spec, 1),
        (_pattern_comp_spec, 1),
        (_subquery_spec, 1),
    ],
    ids=["literal", "pattern comprehension", "subquery"],
)
def test_large_range_keeps_main_result_without_iterating(
    build_spec: Callable[[object], tuple[object, ...]], raw_index: int
) -> None:
    big_range = range(10**9)
    spec = build_spec(big_range)
    assert spec[raw_index] is big_range


@pytest.mark.parametrize(
    ("build_spec", "raw_index"),
    [
        (_literal_spec, 1),
        (_pattern_comp_spec, 1),
        (_subquery_spec, 1),
    ],
    ids=["literal", "pattern comprehension", "subquery"],
)
@pytest.mark.parametrize(
    "container_factory",
    [_RaisingIterSequence, _RaisingIterMapping],
    ids=["raising sequence", "raising mapping"],
)
def test_raising_custom_iterables_keep_main_result(
    build_spec: Callable[[object], tuple[object, ...]],
    raw_index: int,
    container_factory: Callable[[], object],
) -> None:
    value = container_factory()
    spec = build_spec(value)
    assert spec[raw_index] is value


@pytest.mark.parametrize(
    ("build_spec", "raw_index"),
    [
        (_literal_spec, 1),
        (_pattern_comp_spec, 1),
        (_subquery_spec, 1),
    ],
    ids=["literal", "pattern comprehension", "subquery"],
)
def test_custom_abc_containers_are_iterated_zero_times_like_main(
    build_spec: Callable[[object], tuple[object, ...]], raw_index: int
) -> None:
    sequence = _CountingSequence()
    before_sequence = _CountingSequence.iterations
    sequence_spec = build_spec(sequence)
    assert sequence_spec[raw_index] is sequence
    assert _CountingSequence.iterations == before_sequence

    mapping = _CountingMapping()
    before_mapping = _CountingMapping.iterations
    mapping_spec = build_spec(mapping)
    assert mapping_spec[raw_index] is mapping
    assert _CountingMapping.iterations == before_mapping


def test_valid_non_bmp_control_round_trips() -> None:
    assert lit(NON_BMP).to_spec() == ("lit", NON_BMP)
    assert lit(NON_BMP).to_spec_dict()["expr"] == ("lit", NON_BMP)
    assert lit([NON_BMP]).to_spec_dict()["expr"] == ("lit", [NON_BMP])
    compiled = Query().return_(v=lit(NON_BMP)).compile("cypher")
    assert NON_BMP in compiled.parameters.values()
    spec_compiled = compile_query_from_spec(_projection(NON_BMP), "cypher")
    assert NON_BMP in spec_compiled["parameters"].values()
    registry = SchemaRegistry()
    registry.register_node("N", ["N"], {NON_BMP: {"type": "str"}})
    node = registry.get_node("N")
    assert node is not None
    assert NON_BMP in node["fields"]
    registry.register_relationship("R", "R", fields={NON_BMP: {"type": "str"}})
    rel = registry.get_relationship("R")
    assert rel is not None
    assert NON_BMP in rel["fields"]
