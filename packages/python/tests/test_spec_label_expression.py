"""Query Spec ``LabelExpr`` forms and the typed Python label-expression helpers."""

from __future__ import annotations

import pytest
from voyager_ogm import (
    ANY_LABEL,
    Field,
    Mapped,
    Node,
    Query,
    Relationship,
    VoyagerError,
    label,
)
from voyager_ogm._voyager_rs import compile_query_from_spec
from voyager_ogm.expressions import (
    LabelExpr,
    PatternCompExpr,
    PropExpr,
)


class LabelPerson(Node):
    __label__ = "LabelPerson"
    name: Mapped[str] = Field()


class LabelKnows(Relationship):
    __type__ = "LABEL_KNOWS"


NODE_FORMS = [
    ({"label": "Person"}, "MATCH (n:Person) RETURN n.name"),
    (
        {"and": [{"label": "Person"}, {"label": "Employee"}]},
        "MATCH (n:Person:Employee) RETURN n.name",
    ),
    (
        {"or": [{"label": "Person"}, {"label": "Company"}]},
        "MATCH (n:(Person|Company)) RETURN n.name",
    ),
    ({"not": {"label": "Inactive"}}, "MATCH (n:!Inactive) RETURN n.name"),
    ({"wildcard": True}, "MATCH (n:%) RETURN n.name"),
    (
        {
            "and": [
                {"or": [{"label": "Person"}, {"label": "Company"}]},
                {"not": {"label": "Inactive"}},
            ]
        },
        "MATCH (n:(Person|Company)&!Inactive) RETURN n.name",
    ),
]

NODE_HELPERS = [
    (label("Person"), "MATCH (n:Person) RETURN n.name"),
    (label("Person") & label("Employee"), "MATCH (n:Person:Employee) RETURN n.name"),
    (label("Person") | label("Company"), "MATCH (n:(Person|Company)) RETURN n.name"),
    (~label("Inactive"), "MATCH (n:!Inactive) RETURN n.name"),
    (ANY_LABEL, "MATCH (n:%) RETURN n.name"),
    (
        (label("Person") | label("Company")) & ~label("Inactive"),
        "MATCH (n:(Person|Company)&!Inactive) RETURN n.name",
    ),
]

EDGE_FORMS = [
    ({"label": "KNOWS"}, "MATCH (a)-[r:KNOWS]->(b) RETURN a.name"),
    (
        {"or": [{"label": "KNOWS"}, {"label": "LIKES"}]},
        "MATCH (a)-[r:KNOWS|LIKES]->(b) RETURN a.name",
    ),
    (
        {"and": [{"label": "KNOWS"}, {"label": "LIKES"}]},
        "MATCH (a)-[r:KNOWS&LIKES]->(b) RETURN a.name",
    ),
    ({"not": {"label": "KNOWS"}}, "MATCH (a)-[r:!KNOWS]->(b) RETURN a.name"),
    ({"wildcard": True}, "MATCH (a)-[r:%]->(b) RETURN a.name"),
]


def _node_spec(label_field: object) -> dict[str, object]:
    return {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "n", label_field]]]}],
        "projections": [["field", "n", "name", None]],
    }


def _edge_spec(type_field: object) -> dict[str, object]:
    return {
        "spec_version": 1,
        "matches": [
            {
                "paths": [
                    [
                        ["node", "a", []],
                        ["edge", "outgoing", type_field, "r"],
                        ["node", "b", []],
                    ]
                ]
            }
        ],
        "projections": [["field", "a", "name", None]],
    }


@pytest.mark.parametrize(("label_field", "statement"), NODE_FORMS)
def test_node_label_expr_compiles(label_field: object, statement: str) -> None:
    compiled = compile_query_from_spec(_node_spec(label_field), "cypher")
    assert compiled["statement"] == statement
    assert compiled["parameters"] == {}


@pytest.mark.parametrize(("type_field", "statement"), EDGE_FORMS)
def test_edge_label_expr_compiles(type_field: object, statement: str) -> None:
    compiled = compile_query_from_spec(_edge_spec(type_field), "cypher")
    assert compiled["statement"] == statement
    assert compiled["parameters"] == {}


def test_label_expr_forms_export_the_legacy_shape_when_they_can() -> None:
    query = Query.match_node("n", labels=label("Person") & label("Employee")).return_("n.name")
    spec = query.to_spec_dict()
    assert spec["matches"][0]["paths"][0][0][2] == ["Person", "Employee"]

    query = Query.match_node("n", labels=label("Person") | label("Company")).return_("n.name")
    spec = query.to_spec_dict()
    assert spec["matches"][0]["paths"][0][0][2] == {
        "or": [{"label": "Person"}, {"label": "Company"}]
    }


@pytest.mark.parametrize(("expr", "statement"), NODE_HELPERS)
def test_python_node_helpers_compile_to_the_spec_statement(expr: object, statement: str) -> None:
    query = Query.match_node("n", labels=expr).return_("n.name")
    assert query.compile("cypher").statement == statement
    exported = query.to_spec_dict()
    assert compile_query_from_spec(exported, "cypher")["statement"] == statement


def test_python_label_helpers_match_the_spec_forms() -> None:
    forms = [
        (label("Person"), {"label": "Person"}),
        (
            label("Person") & label("Employee"),
            {"and": [{"label": "Person"}, {"label": "Employee"}]},
        ),
        (label("Person") | label("Company"), {"or": [{"label": "Person"}, {"label": "Company"}]}),
        (~label("Inactive"), {"not": {"label": "Inactive"}}),
        (ANY_LABEL, {"wildcard": True}),
        (
            (label("Person") | label("Company")) & ~label("Inactive"),
            {
                "and": [
                    {"or": [{"label": "Person"}, {"label": "Company"}]},
                    {"not": {"label": "Inactive"}},
                ]
            },
        ),
    ]
    for expr, expected in forms:
        assert expr.to_spec() == expected
        query = Query.match_node("n", labels=expr).return_("n.name")
        expected_spec = _node_spec(expected)
        assert (
            compile_query_from_spec(expected_spec, "cypher")["statement"]
            == query.compile("cypher").statement
        )


def test_python_label_helpers_are_usable_on_every_edge_direction() -> None:
    expr = label("KNOWS") | label("LIKES")
    expected = {
        "to": "MATCH (a:A)-[r:KNOWS|LIKES]->(b:B) RETURN a.name",
        "from_": "MATCH (a:A)<-[r:KNOWS|LIKES]-(b:B) RETURN a.name",
        "edge": "MATCH (a:A)-[r:KNOWS|LIKES]-(b:B) RETURN a.name",
    }
    for method, statement in expected.items():
        query = Query.match_node("a", labels=["A"])
        getattr(query, method)(expr, "r").node("b", labels=["B"]).return_("a.name")
        assert query.compile("cypher").statement == statement
    query = (
        Query.match_node("a", labels=["A"])
        .to(edge_type=~label("KNOWS"), var="r")
        .node("b", labels=["B"])
        .return_("a.name")
    )
    assert query.compile("cypher").statement == "MATCH (a:A)-[r:!KNOWS]->(b:B) RETURN a.name"


def test_python_label_helpers_reject_invalid_names_at_build_time() -> None:
    for name in ["$$", "a`b", 'a"b', "a\\b", "a\nb", "Bad Label"]:
        with pytest.raises(ValueError):
            Query.match_node("n", labels=label(name)).compile("cypher")


def test_fluent_label_errors_are_invalid_clause_without_a_spec_pointer() -> None:
    with pytest.raises(VoyagerError) as exc_info:
        Query.match_node("n", labels=label("a b")).compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert exc_info.value.path is None
    assert "node label" in str(exc_info.value)

    with pytest.raises(VoyagerError) as exc_info:
        (
            Query.match_node("a", labels=["A"])
            .to(label("a b"), "r")
            .node("b", labels=["B"])
            .compile("cypher")
        )
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert exc_info.value.path is None
    assert "relationship type" in str(exc_info.value)


def test_label_expr_cannot_be_combined_with_a_model_or_alias() -> None:
    with pytest.raises(VoyagerError) as exc_info:
        Query.match(LabelPerson, labels=label("X")).compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "Node model class or alias" in str(exc_info.value)
    assert "label(...)" in str(exc_info.value)

    with pytest.raises(VoyagerError) as exc_info:
        Query.match(LabelPerson.alias("p"), labels=label("X")).compile("cypher")
    assert exc_info.value.code == "INVALID_CLAUSE"

    base = Query.match_node("a", labels=["A"])
    with pytest.raises(VoyagerError) as exc_info:
        base.to(LabelKnows, edge_type=label("X"), var="r")
    assert exc_info.value.code == "INVALID_CLAUSE"
    assert "Relationship model class or alias" in str(exc_info.value)

    with pytest.raises(VoyagerError) as exc_info:
        Query.match_node("a", labels=["A"]).to(label("X"), edge_type="Y")
    assert exc_info.value.code == "INVALID_CLAUSE"


def test_label_expr_repr_parenthesises_by_precedence() -> None:
    assert repr(~(label("A") & label("B"))) == "~(label('A') & label('B'))"
    assert repr((label("A") | label("B")) & label("C")) == (
        "(label('A') | label('B')) & label('C')"
    )
    assert repr(label("A") & (label("B") | label("C"))) == (
        "label('A') & (label('B') | label('C'))"
    )
    assert repr(~(label("A") | ANY_LABEL)) == "~(label('A') | ANY_LABEL)"
    assert repr(~label("A") & label("B")) == "~label('A') & label('B')"


def test_label_expr_conflict_names_a_relationship_type_string() -> None:
    for method in ("to", "from_", "edge"):
        for rel in ("KNOWS", ["KNOWS"]):
            query = Query.match_node("a", labels=["A"])
            with pytest.raises(VoyagerError) as exc_info:
                getattr(query, method)(rel, edge_type=label("X"), var="r")
            assert exc_info.value.code == "INVALID_CLAUSE"
            message = str(exc_info.value)
            assert "relationship type" in message
            assert "Relationship model class or alias" not in message


def test_pattern_comprehension_sequence_path_accepts_label_expr_objects() -> None:
    path = [
        ["node", "n", {"label": "A"}],
        ["edge", "outgoing", {"or": [{"label": "T1"}, {"label": "T2"}]}, "r"],
        ["node", "m", ["B"]],
    ]
    query = Query.match_node("p", ["P"]).return_(x=PatternCompExpr(path, PropExpr("n", "name")))
    assert query.compile("cypher").statement == (
        "MATCH (p:P) RETURN [(n:A)-[r:T1|T2]->(m:B) | n.name] AS x"
    )


def test_label_expr_is_immutable_and_closed() -> None:
    with pytest.raises(AttributeError):
        ANY_LABEL._kind = "label"
    with pytest.raises(AttributeError):
        label("A")._label = "B"
    with pytest.raises(AttributeError):
        LabelExpr.__delattr__(label("A"), "_children")
    with pytest.raises(TypeError):
        LabelExpr("not", _key=object())
    assert ANY_LABEL.to_spec() == {"wildcard": True}
    assert repr(label("A") | label("B")) == "label('A') | label('B')"


def test_label_expr_spec_rejects_malformed_objects() -> None:
    cases = [
        (
            {"label": "A", "or": [{"label": "B"}, {"label": "C"}]},
            "/matches/0/paths/0/0/2",
        ),
        ({"bogus": True}, "/matches/0/paths/0/0/2/bogus"),
        ({"and": [{"label": "A"}]}, "/matches/0/paths/0/0/2/and"),
        ({"or": []}, "/matches/0/paths/0/0/2/or"),
        ({"not": "A"}, "/matches/0/paths/0/0/2/not"),
        ({"wildcard": False}, "/matches/0/paths/0/0/2/wildcard"),
        ({"label": 1}, "/matches/0/paths/0/0/2/label"),
        (
            {"and": [{"label": "A"}, {"label": "$$"}]},
            "/matches/0/paths/0/0/2/and/1/label",
        ),
    ]
    for label_field, path in cases:
        with pytest.raises(VoyagerError) as exc_info:
            compile_query_from_spec(_node_spec(label_field), "cypher")
        assert exc_info.value.code == "INVALID_SPEC"
        assert exc_info.value.path == path


def test_label_expr_spec_rejects_invalid_nested_edge_type() -> None:
    with pytest.raises(VoyagerError) as exc_info:
        compile_query_from_spec(_edge_spec({"not": {"label": "a`b"}}), "cypher")
    assert exc_info.value.code == "INVALID_SPEC"
    assert exc_info.value.path == "/matches/0/paths/0/1/2/not/label"


@pytest.mark.parametrize(
    ("expr", "needle"),
    [
        (label("A") | label("B"), "disjunction"),
        (~label("A"), "negation"),
        (ANY_LABEL, "wildcard"),
    ],
)
def test_falkordb_refuses_node_label_expressions_it_cannot_parse(expr: object, needle: str) -> None:
    query = Query.match_node("n", labels=expr).return_("n.name")
    with pytest.raises(ValueError) as exc_info:
        query.compile("falkordb")
    assert needle in str(exc_info.value)
    assert "falkordb" in str(exc_info.value).lower()


@pytest.mark.parametrize(
    ("expr", "needle"),
    [
        (label("T1") & label("T2"), "conjunction"),
        (~label("T1"), "negation"),
        (ANY_LABEL, "wildcard"),
    ],
)
def test_falkordb_refuses_relationship_expressions_it_cannot_parse(
    expr: object, needle: str
) -> None:
    query = (
        Query.match_node("a", labels=["A"]).to(expr, "r").node("b", labels=["B"]).return_("a.name")
    )
    with pytest.raises(ValueError) as exc_info:
        query.compile("falkordb")
    assert needle in str(exc_info.value)
    assert "falkordb" in str(exc_info.value).lower()


def test_falkordb_allows_the_forms_it_parses() -> None:
    node_query = Query.match_node("n", labels=label("A") & label("B")).return_("n.name")
    assert node_query.compile("falkordb").statement == "MATCH (n:A:B) RETURN n.name"
    edge_query = (
        Query.match_node("a", labels=["A"])
        .to(label("T1") | label("T2"), "r")
        .node("b", labels=["B"])
        .return_("a.name")
    )
    assert edge_query.compile("falkordb").statement == "MATCH (a:A)-[r:T1|T2]->(b:B) RETURN a.name"


def test_duckpgq_refuses_disjunctions_it_cannot_parse() -> None:
    node_query = Query.match_node("n", labels=label("A") | label("B")).return_("n.name")
    with pytest.raises(ValueError, match="disjunction"):
        node_query.compile("duckpgq")
    edge_query = (
        Query.match_node("a", labels=["A"])
        .to(label("T1") | label("T2"), "r")
        .node("b", labels=["B"])
        .return_("a.name")
    )
    with pytest.raises(ValueError, match="alternation"):
        edge_query.compile("duckpgq")


def test_sql_pgq_accepts_disjunctions() -> None:
    node_query = Query.match_node("n", labels=label("Person") | label("Company")).return_("n.name")
    assert node_query.compile("sql_pgq").statement == (
        'SELECT * FROM GRAPH_TABLE (graph_table MATCH ("n" IS "Person" | "Company") '
        'COLUMNS ("n"."name"))'
    )
    edge_query = (
        Query.match_node("a", labels=["A"])
        .to(label("KNOWS") | label("LIKES"), "r")
        .node("b", labels=["B"])
        .return_("a.name")
    )
    assert edge_query.compile("sql_pgq").statement == (
        'SELECT * FROM GRAPH_TABLE (graph_table MATCH ("a" IS "A") '
        '-["r" IS "KNOWS" | "LIKES"]-> ("b" IS "B") COLUMNS ("a"."name"))'
    )
