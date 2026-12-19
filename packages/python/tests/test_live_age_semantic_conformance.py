"""Live Apache AGE semantic conformance checks.

Queries are built with the fluent API and executed as Voyager-compiled text.
Where AGE still returns a wrong result or errors for a shape Voyager does not
rewrite, the test asserts the observed engine result and comments the value
other engines return. The fixture graph uses the zz_fix680c_ prefix and is
dropped after the module. An unreachable AGE skips unless
VOYAGER_LIVE_REQUIRED=1.
"""

from __future__ import annotations

import os
import socket
import uuid
from collections.abc import Iterator

import pytest
from conftest import get_test_host
from voyager_ogm import (
    Field,
    Mapped,
    Node,
    Path,
    Query,
    Session,
    VoyagerError,
    col,
    fn,
    lit,
    param,
)

pytestmark = pytest.mark.live

HOST = get_test_host()
AGE_PORT = int(os.environ.get("VOYAGER_TEST_AGE_PORT", "5455"))
AGE_URI = f"postgresql://postgres:voyagerpass123@{HOST}:{AGE_PORT}/voyager_graph"
PASSWORD = "voyagerpass123"
LABEL = "zz_fix680c_Node"
REL_TYPE = "zz_fix680c_R"


class LiveSemanticNode(Node):
    __label__ = LABEL

    name: Mapped[str] = Field()
    score: Mapped[int] = Field()
    flag: Mapped[bool] = Field()
    fval: Mapped[float] = Field(default=0.0)


def _required() -> bool:
    return os.environ.get("VOYAGER_LIVE_REQUIRED", "").strip().lower() in {
        "1",
        "true",
        "yes",
    }


def _port_open(port: int) -> bool:
    try:
        with socket.create_connection((HOST, port), timeout=1.0):
            return True
    except OSError:
        return False


def _require_age() -> None:
    if _port_open(AGE_PORT):
        return
    message = f"Apache AGE is not reachable on {HOST}:{AGE_PORT}"
    if _required():
        pytest.fail(f"VOYAGER_LIVE_REQUIRED is set: {message}")
    print(f"[SKIP] {message}")
    pytest.skip(message)


@pytest.fixture(scope="module")
def age_graph() -> Iterator[str]:
    _require_age()
    psycopg = pytest.importorskip("psycopg")
    graph = f"zz_fix680c_live_{uuid.uuid4().hex[:10]}"
    conn = psycopg.connect(
        host=HOST,
        port=AGE_PORT,
        user="postgres",
        password=PASSWORD,
        dbname="voyager_graph",
        autocommit=True,
        connect_timeout=3,
    )
    try:
        with conn.cursor() as cur:
            cur.execute("LOAD 'age';")
            cur.execute('SET search_path = ag_catalog, "$user", public;')
            cur.execute("SELECT ag_catalog.create_graph(%s);", (graph,))
            cur.execute(
                f"SELECT * FROM cypher('{graph}', $$ "
                f"CREATE (a:{LABEL} {{name: 'Alice', score: 3, flag: true}}), "
                f"(b:{LABEL} {{name: 'Bob', score: 9, flag: false}}), "
                f"(c:{LABEL} {{name: '甲', score: 10, flag: true}}), "
                f"(e:{LABEL} {{name: '', score: 1, flag: false}}), "
                f"(f:{LABEL} {{name: '😀', score: 2, flag: true}}), "
                f"(g:{LABEL} {{name: 'e\\u0301', score: 4, flag: true}}), "
                f"(h:{LABEL} {{name: 'a', score: 5, flag: true}}), "
                f"(i:{LABEL} {{name: 'B', score: 6, flag: false}}), "
                f"(big:{LABEL} {{name: 'big', score: 9007199254740993, flag: true}}), "
                f"(ff:{LABEL} {{name: 'ff', score: 7, fval: 9007199254740994.0, flag: false}}), "
                f"(n:{LABEL} {{score: 0, flag: true}}), "
                f"(a)-[:{REL_TYPE}]->(b), "
                f"(b)-[:{REL_TYPE}]->(c), "
                f"(c)-[:{REL_TYPE}]->(a) "
                "$$) AS (v agtype);"
            )
        yield graph
    finally:
        try:
            with conn.cursor() as cur:
                cur.execute("LOAD 'age';")
                cur.execute('SET search_path = ag_catalog, "$user", public;')
                cur.execute("SELECT ag_catalog.drop_graph(%s, true);", (graph,))
        finally:
            conn.close()


@pytest.fixture
def session(age_graph: str) -> Iterator[Session]:
    live = Session(
        AGE_URI,
        dialect="age",
        graph_name=age_graph,
        backend="native",
        pool_size=1,
    )
    try:
        yield live
    finally:
        live.close()


def test_live_age_in_literal_list_null_logic_is_inlined(age_graph: str, session: Session) -> None:
    p = LiveSemanticNode.alias("p")

    hit = Query.match(p).where(p.name == "Alice").return_(value=p.score.in_([3, None]))
    compiled = hit.compile("age", graph_name=age_graph)
    assert "p.score IN [$__v1, $__v2]" in compiled.statement
    assert compiled.parameters == {"__v0": "Alice", "__v1": 3, "__v2": None}
    assert session.execute(hit).all() == [{"value": True}]

    miss = Query.match(p).where(p.name == "Alice").return_(value=p.score.in_([999, None]))
    assert session.execute(miss).all() == [{"value": None}]

    string_hit = Query.match(p).where(p.name == "Alice").return_(value=p.name.in_(["Alice", None]))
    compiled = string_hit.compile("age", graph_name=age_graph)
    assert "p.name IN [$__v1, $__v2]" in compiled.statement
    assert session.execute(string_hit).all() == [{"value": True}]

    string_miss = Query.match(p).where(p.name == "Alice").return_(value=p.name.in_(["Zed", None]))
    assert session.execute(string_miss).all() == [{"value": None}]

    bool_hit = Query.match(p).where(p.name == "Alice").return_(value=p.flag.in_([True, None]))
    assert session.execute(bool_hit).all() == [{"value": True}]

    bool_miss = Query.match(p).where(p.name == "Alice").return_(value=p.flag.in_([False, None]))
    assert session.execute(bool_miss).all() == [{"value": None}]

    not_in_query = Query.match(p).where(p.name == "Alice").return_(value=p.score.not_in([0, None]))
    compiled = not_in_query.compile("age", graph_name=age_graph)
    assert "p.score IN [$__v1, $__v2]" in compiled.statement
    assert session.execute(not_in_query).all() == [{"value": None}]


def test_live_age_in_literal_list_unsafe_shapes_keep_parameter_form(
    age_graph: str, session: Session
) -> None:
    p = LiveSemanticNode.alias("p")

    float_only = Query.match(p).where(p.name == "Alice").return_(value=p.score.in_([3.0]))
    compiled = float_only.compile("age", graph_name=age_graph)
    assert "p.score IN $__v1" in compiled.statement
    assert compiled.parameters == {"__v0": "Alice", "__v1": [3.0]}
    # Expected True for 3 IN [3.0]; AGE parameter lists evaluate numeric membership as False.
    assert session.execute(float_only).all() == [{"value": False}]

    null_float = Query.match(p).where(p.name == "Alice").return_(value=p.score.in_([None, 3.0]))
    compiled = null_float.compile("age", graph_name=age_graph)
    assert "p.score IN $__v1" in compiled.statement
    # Expected True for 3 IN [3.0, null]; AGE parameter lists evaluate it as False.
    assert session.execute(null_float).all() == [{"value": False}]

    float_boundary = (
        Query.match(p).where(p.name == "big").return_(value=p.score.in_([9007199254740992.0]))
    )
    compiled = float_boundary.compile("age", graph_name=age_graph)
    assert "p.score IN $__v1" in compiled.statement
    assert compiled.parameters == {"__v0": "big", "__v1": [9007199254740992.0]}
    assert session.execute(float_boundary).all() == [{"value": False}]

    float_property = (
        Query.match(p).where(p.name == "ff").return_(value=p.fval.in_([9007199254740993]))
    )
    compiled = float_property.compile("age", graph_name=age_graph)
    assert "p.fval IN $__v1" in compiled.statement
    assert compiled.parameters == {"__v0": "ff", "__v1": [9007199254740993]}
    assert session.execute(float_property).all() == [{"value": False}]

    null_bigint = (
        Query.match(p).where(p.name == "big").return_(value=p.score.in_([None, 9007199254740992]))
    )
    compiled = null_bigint.compile("age", graph_name=age_graph)
    assert "p.score IN $__v1" in compiled.statement
    # Expected None for a non-matching value with null in the list; AGE parameter lists
    # evaluate the whole membership as False.
    assert session.execute(null_bigint).all() == [{"value": False}]


def test_live_age_in_literal_list_inlining_works_in_clauses(
    age_graph: str, session: Session
) -> None:
    p = LiveSemanticNode.alias("p")

    with_where = Query.match(p).with_(p).where(p.name.in_(["Alice", None])).return_(p.name)
    compiled = with_where.compile("age", graph_name=age_graph)
    assert "p.name IN [$__v0, $__v1]" in compiled.statement
    assert session.execute(with_where).all() == [{"name": "Alice"}]

    order_by = Query.match(p).return_(name=p.name).order_by(p.score.in_([3, None]))
    compiled = order_by.compile("age", graph_name=age_graph)
    assert "ORDER BY p.score IN [$__v0, $__v1] ASC" in compiled.statement
    assert len(session.execute(order_by).all()) == 11

    with_order = Query.match(p).with_(p).order_by(p.score.in_([3, None])).return_(p.name)
    compiled = with_order.compile("age", graph_name=age_graph)
    assert "WITH p ORDER BY p.score IN [$__v0, $__v1] ASC RETURN p.name" in compiled.statement
    assert len(session.execute(with_order).all()) == 11

    count_query = Query.match(p).where(p.score.in_([3, None])).return_(c=fn.count(p))
    compiled = count_query.compile("age", graph_name=age_graph)
    assert "WHERE p.score IN [$__v0, $__v1]" in compiled.statement
    assert session.execute(count_query).all() == [{"c": 1}]

    grouped = Query.match(p).return_(flag=p.flag, hit=p.score.in_([3, None]), c=fn.count(p))
    compiled = grouped.compile("age", graph_name=age_graph)
    assert "p.score IN [$__v0, $__v1] AS hit" in compiled.statement
    rows = session.execute(grouped).all()
    assert rows
    assert sum(row["c"] for row in rows) == 11

    distinct_same = (
        Query.match(p)
        .return_(hit=p.score.in_([3, None]))
        .distinct()
        .order_by(p.score.in_([3, None]))
    )
    compiled = distinct_same.compile("age", graph_name=age_graph)
    assert compiled.statement.count("p.score IN [$__v0, $__v1]") == 2
    assert {row["hit"] for row in session.execute(distinct_same).all()} == {True, None}

    distinct_alias = (
        Query.match(p).return_(hit=p.score.in_([3, None])).distinct().order_by(col("hit"))
    )
    compiled = distinct_alias.compile("age", graph_name=age_graph)
    assert "ORDER BY hit ASC" in compiled.statement
    assert {row["hit"] for row in session.execute(distinct_alias).all()} == {True, None}


def test_live_age_size_and_char_length_fold_literals_and_keep_byte_length_for_properties(
    age_graph: str, session: Session
) -> None:
    p = LiveSemanticNode.alias("p")
    literals = (
        Query.match(p)
        .where(p.name == "Alice")
        .return_(
            multibyte=fn.size("甲"),
            char_multibyte=fn.char_length("甲"),
            empty=fn.size(""),
            emoji=fn.size("😀"),
            char_emoji=fn.char_length("😀"),
            combining=fn.size("e\u0301"),
            char_combining=fn.char_length("e\u0301"),
            ascii_value=fn.size("Alice"),
            null_value=fn.char_length(None),
        )
    )
    compiled = literals.compile("age", graph_name=age_graph)
    assert "split(" not in compiled.statement
    assert "CASE WHEN" not in compiled.statement
    assert "reduce(" not in compiled.statement
    assert session.execute(literals).all() == [
        {
            "multibyte": 1,
            "char_multibyte": 1,
            "empty": 0,
            "emoji": 1,
            "char_emoji": 1,
            "combining": 2,
            "char_combining": 2,
            "ascii_value": 5,
            "null_value": None,
        }
    ]

    properties = (
        Query.match(p)
        .where(p.name.in_(["Alice", "甲", "😀", "e\u0301", ""]))
        .return_(name=p.name, length=fn.char_length(p.name), size_value=fn.size(p.name))
    )
    compiled = properties.compile("age", graph_name=age_graph)
    assert "size(p.name)" in compiled.statement
    assert "split(" not in compiled.statement
    # Expected code points 5/1/1/2/0; AGE's standard size() counts UTF-8 bytes.
    assert {
        row["name"]: (row["length"], row["size_value"]) for row in session.execute(properties).all()
    } == {
        "Alice": (5, 5),
        "甲": (3, 3),
        "😀": (4, 4),
        "e\u0301": (3, 3),
        "": (0, 0),
    }

    null_property = Query.match(p).where(p.score == 0).return_(value=fn.char_length(p.name))
    assert session.execute(null_property).all() == [{"value": None}]


def test_live_age_size_and_char_length_outside_simple_shapes_keep_byte_length(
    age_graph: str, session: Session
) -> None:
    p = LiveSemanticNode.alias("p")
    query = (
        Query.match(p)
        .where(p.name == "甲")
        .return_(
            property_size=fn.size(p.name),
            function_char_length=fn.char_length(fn.to_lower(p.name)),
        )
    )
    compiled = query.compile("age", graph_name=age_graph)
    assert "size(p.name)" in compiled.statement
    assert "size(toLower(p.name))" in compiled.statement
    assert "split(" not in compiled.statement
    # Expected 1 character for each; AGE returns UTF-8 byte length 3 for the
    # untyped property and the function-call shape outside the narrow rewrite.
    assert session.execute(query).all() == [{"property_size": 3, "function_char_length": 3}]


def test_live_age_replace_folds_all_literal_calls_and_keeps_standard_otherwise(
    age_graph: str, session: Session
) -> None:
    p = LiveSemanticNode.alias("p")
    literals = (
        Query.match(p)
        .where(p.name == "Alice")
        .return_(
            basic=fn.replace("a", "", "x"),
            empty_source=fn.replace("", "", "x"),
            emoji_source=fn.replace("😀", "", "|"),
            combining_source=fn.replace("e\u0301", "", "|"),
            empty_replacement=fn.replace("😀", "", ""),
            null_replacement=fn.replace("a", "", None),
        )
    )
    compiled = literals.compile("age", graph_name=age_graph)
    assert "reduce(" not in compiled.statement
    assert "CASE WHEN" not in compiled.statement
    assert "split(" not in compiled.statement
    assert session.execute(literals).all() == [
        {
            "basic": "xax",
            "empty_source": "x",
            "emoji_source": "|?|?|",
            "combining_source": "|e|́|",
            "empty_replacement": "😀",
            "null_replacement": None,
        }
    ]

    properties = (
        Query.match(p)
        .where(p.name.in_(["Alice", "甲", "😀", "e\u0301", ""]))
        .return_(name=p.name, replaced=fn.replace(p.name, "", "|"))
    )
    compiled = properties.compile("age", graph_name=age_graph)
    assert "replace(p.name, $__v1, $__v2)" in compiled.statement
    assert "reduce(" not in compiled.statement
    # Standard AGE replace() with an empty search leaves the source unchanged.
    assert {row["name"]: row["replaced"] for row in session.execute(properties).all()} == {
        "Alice": "Alice",
        "甲": "甲",
        "😀": "😀",
        "e\u0301": "e\u0301",
        "": "",
    }

    null_property = Query.match(p).where(p.score == 0).return_(value=fn.replace(p.name, "", "|"))
    assert session.execute(null_property).all() == [{"value": None}]

    random_replacement = (
        Query.match(p)
        .where(p.name == "Alice")
        .return_(value=fn.replace("a", "", fn.to_string(fn.rand())))
    )
    compiled = random_replacement.compile("age", graph_name=age_graph)
    assert "replace($__v1, $__v2, toString(rand()))" in compiled.statement
    assert compiled.statement.count("rand()") == 1
    assert "reduce(" not in compiled.statement
    assert "CASE WHEN" not in compiled.statement
    assert session.execute(random_replacement).all() == [{"value": "a"}]

    function_source = (
        Query.match(p)
        .where(p.name == "Alice")
        .return_(value=fn.replace(fn.to_upper(p.name), "", "x"))
    )
    compiled = function_source.compile("age", graph_name=age_graph)
    assert "replace(toUpper(p.name)" in compiled.statement
    assert session.execute(function_source).all() == [{"value": "ALICE"}]


def test_live_age_replace_outside_simple_shapes_keeps_standard_emission(
    age_graph: str, session: Session
) -> None:
    p = LiveSemanticNode.alias("p")
    random_replacement = (
        Query.match(p)
        .where(p.name == "Alice")
        .return_(value=fn.replace("a", "", fn.to_string(fn.rand())))
    )
    compiled = random_replacement.compile("age", graph_name=age_graph)
    assert "replace($__v1, $__v2, toString(rand()))" in compiled.statement
    assert compiled.statement.count("rand()") == 1
    assert "reduce(" not in compiled.statement
    assert "CASE WHEN" not in compiled.statement
    # AGE's standard replace() no-ops on an empty search; the rewrite is skipped
    # rather than duplicating rand() around the source string.
    assert session.execute(random_replacement).all() == [{"value": "a"}]

    function_source = (
        Query.match(p)
        .where(p.name == "Alice")
        .return_(value=fn.replace(fn.to_upper(p.name), "", "x"))
    )
    compiled = function_source.compile("age", graph_name=age_graph)
    assert "replace(toUpper(p.name)" in compiled.statement
    assert "reduce(" not in compiled.statement
    # Standard AGE replace() with an empty search leaves the source unchanged.
    assert session.execute(function_source).all() == [{"value": "ALICE"}]


def test_live_age_string_literal_order_folds_and_other_comparisons_follow_collation(
    age_graph: str, session: Session
) -> None:
    p = LiveSemanticNode.alias("p")
    folded = (
        Query.match(p)
        .where(p.name == "Alice")
        .return_(
            ascii_case=lit("a") < lit("B"),
            unicode_order=lit("z") < lit("Ā"),
        )
    )
    compiled = folded.compile("age", graph_name=age_graph)
    assert "false" in compiled.statement and "true" in compiled.statement
    assert session.execute(folded).all() == [{"ascii_case": False, "unicode_order": True}]

    property_query = Query.match(p).where(p.name < "B").return_(p.name)
    compiled = property_query.compile("age", graph_name=age_graph)
    assert "WHERE p.name < $__v0" in compiled.statement
    # Expected code-point rows are {"", "Alice"}; PostgreSQL collation also sorts
    # "a" and "😀" below "B".
    assert {row["name"] for row in session.execute(property_query).all()} == {
        "",
        "Alice",
        "a",
        "😀",
    }

    function_query = Query.match(p).where(fn.to_lower(p.name) < "B").return_(p.name)
    compiled = function_query.compile("age", graph_name=age_graph)
    assert "WHERE toLower(p.name) < $__v0" in compiled.statement
    assert {row["name"] for row in session.execute(function_query).all()} == {
        "",
        "Alice",
        "B",
        "a",
        "😀",
    }


def test_live_age_numeric_boundary_shapes_return_engine_results(
    age_graph: str, session: Session
) -> None:
    p = LiveSemanticNode.alias("p")
    literals = (
        Query.match(p)
        .where(p.name == "Alice")
        .return_(eq=lit(9007199254740993) == lit(9007199254740992.0))
    )
    compiled = literals.compile("age", graph_name=age_graph)
    assert "RETURN $__v1 = $__v2 AS eq" in compiled.statement
    # Expected False; AGE compares mixed int64/float operands through double precision.
    assert session.execute(literals).all() == [{"eq": True}]

    float_boundary = Query.match(p).where(p.score == 9007199254740992.0).return_(p.name)
    compiled = float_boundary.compile("age", graph_name=age_graph)
    assert "WHERE p.score = $__v0" in compiled.statement
    # Expected [] for score 9007199254740993; AGE matches it against the float literal.
    assert session.execute(float_boundary).all() == [{"name": "big"}]

    int_boundary = Query.match(p).where(p.score == 9007199254740993).return_(p.name)
    compiled = int_boundary.compile("age", graph_name=age_graph)
    assert "WHERE p.score = $__v0" in compiled.statement
    assert session.execute(int_boundary).all() == [{"name": "big"}]


def test_live_age_comma_pattern_reuses_relationship(age_graph: str, session: Session) -> None:
    a = LiveSemanticNode.alias("a")
    b = LiveSemanticNode.alias("b")
    c = LiveSemanticNode.alias("c")
    d = LiveSemanticNode.alias("d")
    query = Query.match_patterns(
        Path.match(a).to(REL_TYPE).node(b).pattern().node(c).to(REL_TYPE).node(d)
    ).return_(total=fn.count(col("a")))
    compiled = query.compile("age", graph_name=age_graph)
    assert "), (" in compiled.statement
    # Expected 6 ordered distinct pairs of 3 edges; AGE reuses one relationship
    # across comma-separated patterns and returns 9.
    assert session.execute(query).all() == [{"total": 9}]


def test_live_age_runtime_parameter_in_list_documents_engine_behavior(
    session: Session,
) -> None:
    p = LiveSemanticNode.alias("p")
    numeric_query = (
        Query.match(p).where(p.name == "Alice").return_(value=p.score.in_(param("names")))
    )
    compiled = numeric_query.compile("age", graph_name=session.graph_name)
    assert "p.score IN $names" in compiled.statement
    # Expected True for 3 IN [3.0]; AGE 1.8.0 evaluates the parameter list as False.
    assert session.execute(numeric_query, {"names": [3.0]}).all() == [{"value": False}]

    null_query = (
        Query.match(p).where(p.name == "Alice").return_(value=p.score.not_in(param("names")))
    )
    # Expected None for NOT (3 IN [0, null]); AGE 1.8.0 evaluates the parameter list
    # as False and NOT False as True.
    assert session.execute(null_query, {"names": [0, None]}).all() == [{"value": True}]


def test_live_age_constant_folds_apply_in_return_with_and_where(
    age_graph: str, session: Session
) -> None:
    p = LiveSemanticNode.alias("p")

    return_query = (
        Query.match(p)
        .where(p.name == "Alice")
        .return_(
            char_literal=fn.char_length("甲"),
            size_literal=fn.size("😀"),
            replace_literal=fn.replace("a", "", "x"),
            char_null=fn.char_length(None),
        )
    )
    compiled = return_query.compile("age", graph_name=age_graph)
    assert "split(" not in compiled.statement
    assert "reduce(" not in compiled.statement
    assert "CASE WHEN" not in compiled.statement
    assert compiled.parameters == {
        "__v0": "Alice",
        "__v1": 1,
        "__v2": "xax",
        "__v3": None,
    }
    assert session.execute(return_query).all() == [
        {"char_literal": 1, "size_literal": 1, "replace_literal": "xax", "char_null": None}
    ]

    with_query = (
        Query.match(p)
        .where(p.name == "Alice")
        .with_(
            char_literal=fn.char_length("甲"),
            replace_literal=fn.replace("a", "", "x"),
        )
        .return_(char_literal=col("char_literal"), replace_literal=col("replace_literal"))
    )
    compiled = with_query.compile("age", graph_name=age_graph)
    assert "WITH $__v1 AS char_literal, $__v2 AS replace_literal" in compiled.statement
    assert "split(" not in compiled.statement
    assert "reduce(" not in compiled.statement
    assert "CASE WHEN" not in compiled.statement
    assert session.execute(with_query).all() == [{"char_literal": 1, "replace_literal": "xax"}]

    where_query = (
        Query.match(p)
        .where(
            p.name == "Alice",
            fn.char_length("甲") == 1,
            fn.size("😀") == 1,
            fn.replace("a", "", "x") == "xax",
            fn.char_length(None).is_null(),
        )
        .return_(p.name)
    )
    compiled = where_query.compile("age", graph_name=age_graph)
    assert "split(" not in compiled.statement
    assert "reduce(" not in compiled.statement
    assert "CASE WHEN" not in compiled.statement
    assert session.execute(where_query).all() == [{"name": "Alice"}]


def test_live_age_constant_folds_apply_in_order_by_and_distinct_order_by(
    age_graph: str, session: Session
) -> None:
    p = LiveSemanticNode.alias("p")

    order_query = (
        Query.match(p)
        .return_(name=p.name)
        .order_by(fn.char_length("甲"))
        .order_by(fn.size("😀"))
        .order_by(fn.replace("a", "", "x"))
    )
    compiled = order_query.compile("age", graph_name=age_graph)
    assert "ORDER BY $__v0 ASC, $__v0 ASC, $__v1 ASC" in compiled.statement
    assert compiled.parameters == {"__v0": 1, "__v1": "xax"}
    assert "split(" not in compiled.statement
    assert "reduce(" not in compiled.statement
    assert "CASE WHEN" not in compiled.statement
    assert len(session.execute(order_query).all()) == 11

    with_order_query = (
        Query.match(p)
        .with_(p)
        .order_by(fn.char_length("甲"))
        .order_by(fn.replace("a", "", "x"))
        .return_(p.name)
    )
    compiled = with_order_query.compile("age", graph_name=age_graph)
    assert "WITH p ORDER BY $__v0 ASC, $__v1 ASC RETURN p.name" in compiled.statement
    assert compiled.parameters == {"__v0": 1, "__v1": "xax"}
    assert len(session.execute(with_order_query).all()) == 11

    distinct_order_query = (
        Query.match(p).return_(n=fn.char_length("甲")).distinct().order_by(fn.char_length("甲"))
    )
    compiled = distinct_order_query.compile("age", graph_name=age_graph)
    assert "RETURN DISTINCT $__v0 AS n ORDER BY $__v0 ASC" in compiled.statement
    assert compiled.parameters == {"__v0": 1}
    assert "split(" not in compiled.statement
    assert "CASE WHEN" not in compiled.statement
    assert session.execute(distinct_order_query).all() == [{"n": 1}]

    distinct_replace_query = (
        Query.match(p)
        .return_(s=fn.replace("a", "", "x"))
        .distinct()
        .order_by(fn.replace("a", "", "x"))
    )
    compiled = distinct_replace_query.compile("age", graph_name=age_graph)
    assert "RETURN DISTINCT $__v0 AS s ORDER BY $__v0 ASC" in compiled.statement
    assert compiled.parameters == {"__v0": "xax"}
    assert "reduce(" not in compiled.statement
    assert "CASE WHEN" not in compiled.statement
    assert session.execute(distinct_replace_query).all() == [{"s": "xax"}]

    with_distinct_order = (
        Query.match(p)
        .with_(n=fn.char_length("甲"), distinct=True)
        .order_by(fn.char_length("甲"))
        .return_(col("n"))
    )
    compiled = with_distinct_order.compile("age", graph_name=age_graph)
    assert "WITH DISTINCT $__v0 AS n ORDER BY $__v0 ASC RETURN n" in compiled.statement
    assert compiled.parameters == {"__v0": 1}
    assert session.execute(with_distinct_order).all() == [{"n": 1}]


def test_live_age_constant_folds_apply_next_to_and_inside_aggregates(
    age_graph: str, session: Session
) -> None:
    p = LiveSemanticNode.alias("p")

    grouped = Query.match(p).return_(n=fn.size("甲"), c=fn.count(p))
    compiled = grouped.compile("age", graph_name=age_graph)
    assert "split(" not in compiled.statement
    assert "CASE WHEN" not in compiled.statement
    assert session.execute(grouped).all() == [{"n": 1, "c": 11}]

    grouped_replace = Query.match(p).return_(s=fn.replace("a", "", "x"), c=fn.count(p))
    compiled = grouped_replace.compile("age", graph_name=age_graph)
    assert "reduce(" not in compiled.statement
    assert "CASE WHEN" not in compiled.statement
    assert session.execute(grouped_replace).all() == [{"s": "xax", "c": 11}]

    inside_aggregate = Query.match(p).return_(
        count=fn.count(fn.size("甲")),
        values=fn.collect(fn.replace("😀", "", "|")),
    )
    compiled = inside_aggregate.compile("age", graph_name=age_graph)
    assert "split(" not in compiled.statement
    assert "reduce(" not in compiled.statement
    assert "CASE WHEN" not in compiled.statement
    rows = session.execute(inside_aggregate).all()
    assert len(rows) == 1
    assert rows[0]["count"] == 11
    assert rows[0]["values"] == ["|?|?|"] * 11


def test_live_age_non_literal_functions_keep_standard_emission_in_order_by(
    age_graph: str, session: Session
) -> None:
    p = LiveSemanticNode.alias("p")

    char_query = Query.match(p).return_(name=p.name).order_by(fn.char_length(p.name))
    compiled = char_query.compile("age", graph_name=age_graph)
    assert "ORDER BY size(p.name) ASC" in compiled.statement
    assert "split(" not in compiled.statement
    assert "CASE WHEN" not in compiled.statement
    char_rows = session.execute(char_query).all()
    assert len(char_rows) == 11
    char_lengths = [
        len(row["name"].encode("utf-8")) for row in char_rows if row["name"] is not None
    ]
    # Standard AGE emission orders by size() byte length.
    assert char_lengths == sorted(char_lengths)

    size_query = Query.match(p).return_(name=p.name).order_by(fn.size("甲"))
    compiled = size_query.compile("age", graph_name=age_graph)
    assert "ORDER BY $__v0 ASC" in compiled.statement
    assert compiled.parameters == {"__v0": 1}
    assert "split(" not in compiled.statement
    assert len(session.execute(size_query).all()) == 11

    replace_query = Query.match(p).return_(name=p.name).order_by(fn.replace(p.name, "", "x"))
    compiled = replace_query.compile("age", graph_name=age_graph)
    assert "ORDER BY replace(p.name, $__v0, $__v1) ASC" in compiled.statement
    assert compiled.parameters == {"__v0": "", "__v1": "x"}
    assert "reduce(" not in compiled.statement
    assert "split(" not in compiled.statement
    assert "CASE WHEN" not in compiled.statement
    assert len(session.execute(replace_query).all()) == 11

    with_char = Query.match(p).with_(p).order_by(fn.char_length(p.name)).return_(p.name)
    compiled = with_char.compile("age", graph_name=age_graph)
    assert "WITH p ORDER BY size(p.name) ASC RETURN p.name" in compiled.statement
    assert "split(" not in compiled.statement
    assert len(session.execute(with_char).all()) == 11

    with_size = Query.match(p).with_(p).order_by(fn.size("甲")).return_(p.name)
    compiled = with_size.compile("age", graph_name=age_graph)
    assert "WITH p ORDER BY $__v0 ASC RETURN p.name" in compiled.statement
    assert compiled.parameters == {"__v0": 1}
    assert "split(" not in compiled.statement
    assert len(session.execute(with_size).all()) == 11

    with_replace = Query.match(p).with_(p).order_by(fn.replace(p.name, "", "x")).return_(p.name)
    compiled = with_replace.compile("age", graph_name=age_graph)
    assert "WITH p ORDER BY replace(p.name, $__v0, $__v1) ASC RETURN p.name" in compiled.statement
    assert "reduce(" not in compiled.statement
    assert len(session.execute(with_replace).all()) == 11


def test_live_age_sum_of_projected_avg_errors(session: Session) -> None:
    p = LiveSemanticNode.alias("p")
    query = (
        Query.match(p)
        .where(p.name == "Alice")
        .with_(mean=fn.avg(p.score))
        .return_(total=fn.sum(col("mean")))
    )
    # Expected 3.0; AGE 1.8.0 has no age_sum(double precision) overload for the
    # average value projected through WITH.
    with pytest.raises(VoyagerError) as exc_info:
        session.execute(query)
    assert "age_sum(double precision) does not exist" in str(exc_info.value)
