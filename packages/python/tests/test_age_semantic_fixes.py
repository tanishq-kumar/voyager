"""Compile-time tests for Apache AGE semantic rewrites."""

from __future__ import annotations

from voyager_ogm import (
    CompiledQuery,
    Field,
    Mapped,
    Node,
    Path,
    Query,
    col,
    fn,
    lit,
    node,
    param,
)


@node(label="SemanticPerson")
class SemanticPerson(Node):
    name: Mapped[str] = Field()
    score: Mapped[int] = Field()
    flag: Mapped[bool] = Field()
    fval: Mapped[float] = Field()
    skills: Mapped[list] = Field(default=[])


def _compile(query: Query, dialect: str = "age") -> CompiledQuery:
    if dialect == "age":
        return query.compile("age", graph_name="semantic_graph")
    return query.compile(dialect)


def _assert_age_statement(compiled: CompiledQuery, expected: str) -> None:
    assert f"$$ {expected} $$" in compiled.statement, compiled.statement


def test_age_in_literal_list_inlines_only_null_with_safe_members() -> None:
    p = SemanticPerson.alias("p")

    null_compiled = _compile(Query.match(p).return_(value=p.score.in_([0, None])))
    assert "p.score IN [$__v0, $__v1]" in null_compiled.statement
    assert null_compiled.parameters == {"__v0": 0, "__v1": None}

    for value in ["Alice", True, 9007199254740991, -9007199254740991]:
        compiled = _compile(Query.match(p).return_(value=p.score.in_([value, None])))
        assert "p.score IN [$__v0, $__v1]" in compiled.statement
        assert compiled.parameters == {"__v0": value, "__v1": None}

    for values in [
        [3.0],
        [None, 3.0],
        [None, 9007199254740992],
        [9007199254740992.0],
        [9007199254740993],
        ["Alice", "Bob"],
        [None, [1]],
    ]:
        compiled = _compile(Query.match(p).return_(value=p.score.in_(values)))
        assert "p.score IN $__v0" in compiled.statement
        assert "IN [$__v0" not in compiled.statement
        assert compiled.parameters == {"__v0": values}

    boundary_float = _compile(Query.match(p).return_(value=p.fval.in_([9007199254740993])))
    assert "p.fval IN $__v0" in boundary_float.statement
    assert boundary_float.parameters == {"__v0": [9007199254740993]}

    boundary_int = _compile(Query.match(p).return_(value=p.score.in_([9007199254740992.0])))
    assert "p.score IN $__v0" in boundary_int.statement
    assert boundary_int.parameters == {"__v0": [9007199254740992.0]}

    runtime_param = _compile(Query.match(p).where(p.name.in_(param("names"))).return_(p.name))
    assert "p.name IN $names" in runtime_param.statement
    assert runtime_param.parameters == {}


def test_age_not_in_literal_list_with_null_is_inlined() -> None:
    p = SemanticPerson.alias("p")
    compiled = _compile(Query.match(p).return_(value=p.score.not_in([0, None])))
    assert "NOT (p.score IN [$__v0, $__v1])" in compiled.statement
    assert compiled.parameters == {"__v0": 0, "__v1": None}


def test_age_char_length_and_string_literal_size_fold_to_character_counts() -> None:
    p = SemanticPerson.alias("p")

    for value, expected in [
        ("甲", 1),
        ("", 0),
        ("😀", 1),
        ("e\u0301", 2),
        ("Alice", 5),
    ]:
        for expression in (fn.size(value), fn.char_length(value)):
            compiled = _compile(Query.match(p).return_(n=expression))
            _assert_age_statement(compiled, "MATCH (p:SemanticPerson) RETURN $__v0 AS n")
            assert compiled.parameters == {"__v0": expected}
            assert "split(" not in compiled.statement
            assert "CASE WHEN" not in compiled.statement

    for expression in (fn.size(None), fn.char_length(None)):
        compiled = _compile(Query.match(p).return_(n=expression))
        _assert_age_statement(compiled, "MATCH (p:SemanticPerson) RETURN $__v0 AS n")
        assert compiled.parameters == {"__v0": None}

    property_size = _compile(Query.match(p).return_(n=fn.size(p.name)))
    _assert_age_statement(property_size, "MATCH (p:SemanticPerson) RETURN size(p.name) AS n")

    explicit = _compile(Query.match(p).return_(n=fn.char_length(p.name)))
    _assert_age_statement(explicit, "MATCH (p:SemanticPerson) RETURN size(p.name) AS n")

    parameter = _compile(Query.match(p).return_(n=fn.char_length(param("text"))))
    _assert_age_statement(parameter, "MATCH (p:SemanticPerson) RETURN size($text) AS n")
    assert parameter.parameters == {}

    function_size = _compile(Query.match(p).return_(n=fn.size(fn.to_upper(p.name))))
    _assert_age_statement(
        function_size,
        "MATCH (p:SemanticPerson) RETURN size(toUpper(p.name)) AS n",
    )

    function_char = _compile(Query.match(p).return_(n=fn.char_length(fn.to_lower(p.name))))
    _assert_age_statement(
        function_char,
        "MATCH (p:SemanticPerson) RETURN size(toLower(p.name)) AS n",
    )

    list_size = _compile(Query.match(p).return_(n=fn.size(p.skills)))
    _assert_age_statement(list_size, "MATCH (p:SemanticPerson) RETURN size(p.skills) AS n")

    literal_list = _compile(Query.match(p).return_(n=fn.size([1])))
    _assert_age_statement(literal_list, "MATCH (p:SemanticPerson) RETURN size($__v0) AS n")
    assert literal_list.parameters == {"__v0": [1]}

    for compiled in (property_size, explicit, parameter, function_size, function_char, list_size):
        assert "split(" not in compiled.statement
        assert "reduce(" not in compiled.statement
        assert "CASE WHEN" not in compiled.statement


def test_age_replace_empty_search_folds_only_when_all_arguments_are_literals() -> None:
    p = SemanticPerson.alias("p")

    for source, replacement, expected in [
        ("a", "x", "xax"),
        ("", "x", "x"),
        ("ab", "|", "|a|b|"),
        ("甲", "|", "|甲|"),
        ("e\u0301", "|", "|e|\u0301|"),
        ("😀", "|", "|?|?|"),
        ("😀", "", "😀"),
        ("a", "😀", "😀a😀"),
    ]:
        compiled = _compile(Query.match(p).return_(s=fn.replace(source, "", replacement)))
        _assert_age_statement(compiled, "MATCH (p:SemanticPerson) RETURN $__v0 AS s")
        assert compiled.parameters == {"__v0": expected}

    for source, search, replacement in [
        (None, "", "x"),
        ("a", "", None),
        ("a", None, "x"),
        ("a", "b", None),
    ]:
        compiled = _compile(Query.match(p).return_(s=fn.replace(source, search, replacement)))
        _assert_age_statement(compiled, "MATCH (p:SemanticPerson) RETURN $__v0 AS s")
        assert compiled.parameters == {"__v0": None}

    unchanged = _compile(Query.match(p).return_(s=fn.replace(p.name, "", "x")))
    _assert_age_statement(
        unchanged,
        "MATCH (p:SemanticPerson) RETURN replace(p.name, $__v0, $__v1) AS s",
    )
    assert unchanged.parameters == {"__v0": "", "__v1": "x"}

    nonempty_search = _compile(Query.match(p).return_(s=fn.replace("a", "b", "x")))
    _assert_age_statement(
        nonempty_search,
        "MATCH (p:SemanticPerson) RETURN replace($__v0, $__v1, $__v2) AS s",
    )
    assert nonempty_search.parameters == {"__v0": "a", "__v1": "b", "__v2": "x"}

    runtime_search = _compile(Query.match(p).return_(s=fn.replace(p.name, param("search"), "x")))
    _assert_age_statement(
        runtime_search,
        "MATCH (p:SemanticPerson) RETURN replace(p.name, $search, $__v0) AS s",
    )
    assert runtime_search.parameters == {"__v0": "x"}

    runtime_replacement = _compile(Query.match(p).return_(s=fn.replace("a", "", param("new"))))
    _assert_age_statement(
        runtime_replacement,
        "MATCH (p:SemanticPerson) RETURN replace($__v0, $__v1, $new) AS s",
    )
    assert runtime_replacement.parameters == {"__v0": "a", "__v1": ""}

    function_source = _compile(Query.match(p).return_(s=fn.replace(fn.to_upper(p.name), "", "x")))
    _assert_age_statement(
        function_source,
        "MATCH (p:SemanticPerson) RETURN replace(toUpper(p.name), $__v0, $__v1) AS s",
    )

    nondeterministic = _compile(
        Query.match(p).return_(s=fn.replace("a", "", fn.to_string(fn.rand())))
    )
    _assert_age_statement(
        nondeterministic,
        "MATCH (p:SemanticPerson) RETURN replace($__v0, $__v1, toString(rand())) AS s",
    )
    assert nondeterministic.statement.count("rand()") == 1
    for compiled in (unchanged, runtime_search, function_source, nondeterministic):
        assert "reduce(" not in compiled.statement
        assert "CASE WHEN" not in compiled.statement
        assert "split(" not in compiled.statement


def test_age_string_comparison_folds_only_two_string_literals() -> None:
    p = SemanticPerson.alias("p")

    false_compiled = _compile(Query.match(p).return_(cmp=lit("a") < lit("B")))
    assert "RETURN false AS cmp" in false_compiled.statement
    assert false_compiled.parameters == {}

    true_compiled = _compile(Query.match(p).return_(cmp=lit("z") < lit("Ā")))
    assert "RETURN true AS cmp" in true_compiled.statement

    combining_compiled = _compile(Query.match(p).return_(cmp=lit("e\u0301") < lit("é")))
    assert "RETURN true AS cmp" in combining_compiled.statement

    emoji_compiled = _compile(Query.match(p).return_(cmp=lit("😀") < lit("\uffff")))
    assert "RETURN false AS cmp" in emoji_compiled.statement

    function_comparison = _compile(Query.match(p).where(fn.to_lower(p.name) < "B").return_(p.name))
    assert "WHERE toLower(p.name) < $__v0" in function_comparison.statement
    assert function_comparison.parameters == {"__v0": "B"}

    property_comparison = _compile(Query.match(p).where(p.name < p.name).return_(p.name))
    assert "WHERE p.name < p.name" in property_comparison.statement

    property_literal = _compile(Query.match(p).where(p.name < "B").return_(p.name))
    assert "WHERE p.name < $__v0" in property_literal.statement


def test_age_numeric_boundary_comparisons_compile_with_standard_emission() -> None:
    p = SemanticPerson.alias("p")

    float_boundary = _compile(Query.match(p).where(p.score == 9007199254740992.0).return_(p.name))
    assert "WHERE p.score = $__v0" in float_boundary.statement
    assert float_boundary.parameters == {"__v0": 9007199254740992.0}

    int_boundary = _compile(Query.match(p).where(p.score == 9007199254740993).return_(p.name))
    assert "WHERE p.score = $__v0" in int_boundary.statement
    assert int_boundary.parameters == {"__v0": 9007199254740993}

    literals = _compile(Query.match(p).return_(eq=lit(9007199254740993) == lit(9007199254740992.0)))
    assert "RETURN $__v0 = $__v1 AS eq" in literals.statement
    assert literals.parameters == {"__v0": 9007199254740993, "__v1": 9007199254740992.0}


def test_age_comma_patterns_compile_without_refusal() -> None:
    a = SemanticPerson.alias("a")
    b = SemanticPerson.alias("b")
    c = SemanticPerson.alias("c")
    d = SemanticPerson.alias("d")

    same = Path.match(a).to("E").node(b).pattern().node(c).to("E").node(d)
    compiled = _compile(Query.match_patterns(same).return_(a.name))
    assert "), (" in compiled.statement


def test_age_constant_folds_apply_in_every_clause() -> None:
    p = SemanticPerson.alias("p")

    returned = _compile(Query.match(p).return_(n=fn.char_length("甲")))
    _assert_age_statement(returned, "MATCH (p:SemanticPerson) RETURN $__v0 AS n")
    assert returned.parameters == {"__v0": 1}

    with_clause = _compile(Query.match(p).with_(n=fn.size("甲")).return_(col("n")))
    _assert_age_statement(with_clause, "MATCH (p:SemanticPerson) WITH $__v0 AS n RETURN n")
    assert with_clause.parameters == {"__v0": 1}

    where_clause = _compile(Query.match(p).where(fn.size("甲") == 1).return_(p.name))
    _assert_age_statement(
        where_clause,
        "MATCH (p:SemanticPerson) WHERE $__v0 = $__v1 RETURN p.name",
    )
    assert where_clause.parameters == {"__v0": 1, "__v1": 1}

    order_clause = _compile(Query.match(p).return_(p.name).order_by(fn.char_length("甲")))
    _assert_age_statement(
        order_clause,
        "MATCH (p:SemanticPerson) RETURN p.name ORDER BY $__v0 ASC",
    )
    assert order_clause.parameters == {"__v0": 1}

    with_order = _compile(Query.match(p).with_(p).order_by(fn.size("甲")).return_(p.name))
    _assert_age_statement(
        with_order,
        "MATCH (p:SemanticPerson) WITH p ORDER BY $__v0 ASC RETURN p.name",
    )
    assert with_order.parameters == {"__v0": 1}

    distinct_order = _compile(
        Query.match(p).return_(n=fn.char_length("甲")).distinct().order_by(fn.size("甲"))
    )
    _assert_age_statement(
        distinct_order,
        "MATCH (p:SemanticPerson) RETURN DISTINCT $__v0 AS n ORDER BY $__v0 ASC",
    )
    assert distinct_order.parameters == {"__v0": 1}

    grouped = _compile(Query.match(p).return_(n=fn.size("甲"), c=fn.count(p)))
    _assert_age_statement(grouped, "MATCH (p:SemanticPerson) RETURN $__v0 AS n, count(p) AS c")
    assert grouped.parameters == {"__v0": 1}

    aggregate_arg = _compile(Query.match(p).return_(c=fn.count(fn.size("甲"))))
    _assert_age_statement(aggregate_arg, "MATCH (p:SemanticPerson) RETURN count($__v0) AS c")
    assert aggregate_arg.parameters == {"__v0": 1}


def test_age_non_literal_functions_keep_standard_emission_in_order_by() -> None:
    p = SemanticPerson.alias("p")

    for compiled in [
        _compile(Query.match(p).return_(p.name).order_by(fn.char_length(p.name))),
        _compile(Query.match(p).with_(p).order_by(fn.char_length(p.name)).return_(p.name)),
    ]:
        assert "ORDER BY size(p.name) ASC" in compiled.statement
        assert "split(" not in compiled.statement
        assert "CASE WHEN" not in compiled.statement

    for compiled in [
        _compile(Query.match(p).return_(p.name).order_by(fn.replace(p.name, "", "x"))),
        _compile(Query.match(p).with_(p).order_by(fn.replace(p.name, "", "x")).return_(p.name)),
    ]:
        assert "ORDER BY replace(p.name, $__v0, $__v1) ASC" in compiled.statement
        assert compiled.parameters == {"__v0": "", "__v1": "x"}
        assert "reduce(" not in compiled.statement
        assert "CASE WHEN" not in compiled.statement


def test_non_age_dialects_keep_main_emission_for_touched_functions() -> None:
    p = SemanticPerson.alias("p")
    queries = {
        "in": Query.match(p).where(p.score.in_([3, None])).return_(p.name),
        "size": Query.match(p).return_(n=fn.size("甲")),
        "char_length": Query.match(p).return_(n=fn.char_length(p.name)),
        "char_literal": Query.match(p).return_(n=fn.char_length("甲")),
        "replace": Query.match(p).return_(s=fn.replace(p.name, "", "x")),
        "replace_literal": Query.match(p).return_(s=fn.replace("a", "", "x")),
        "fold": Query.match(p).return_(c=lit("a") < lit("B")),
        "function_order": Query.match(p).where(fn.to_lower(p.name) < "B").return_(p.name),
        "numeric": Query.match(p).return_(eq=lit(9007199254740993) == lit(9007199254740992.0)),
    }
    expected = {
        "cypher": {
            "in": "MATCH (p:SemanticPerson) WHERE p.score IN $__v0 RETURN p.name",
            "size": "MATCH (p:SemanticPerson) RETURN size($__v0) AS n",
            "char_length": "MATCH (p:SemanticPerson) RETURN size(p.name) AS n",
            "char_literal": "MATCH (p:SemanticPerson) RETURN size($__v0) AS n",
            "replace": "MATCH (p:SemanticPerson) RETURN replace(p.name, $__v0, $__v1) AS s",
            "replace_literal": (
                "MATCH (p:SemanticPerson) RETURN replace($__v0, $__v1, $__v2) AS s"
            ),
            "fold": "MATCH (p:SemanticPerson) RETURN $__v0 < $__v1 AS c",
            "function_order": "MATCH (p:SemanticPerson) WHERE toLower(p.name) < $__v0 RETURN p.name",
            "numeric": "MATCH (p:SemanticPerson) RETURN $__v0 = $__v1 AS eq",
        },
        "cypher_25": {
            "in": "MATCH (p:SemanticPerson) WHERE p.score IN $__v0 RETURN p.name",
            "size": "MATCH (p:SemanticPerson) RETURN size($__v0) AS n",
            "char_length": "MATCH (p:SemanticPerson) RETURN char_length(p.name) AS n",
            "char_literal": "MATCH (p:SemanticPerson) RETURN char_length($__v0) AS n",
            "replace": "MATCH (p:SemanticPerson) RETURN replace(p.name, $__v0, $__v1) AS s",
            "replace_literal": (
                "MATCH (p:SemanticPerson) RETURN replace($__v0, $__v1, $__v2) AS s"
            ),
            "fold": "MATCH (p:SemanticPerson) RETURN $__v0 < $__v1 AS c",
            "function_order": "MATCH (p:SemanticPerson) WHERE toLower(p.name) < $__v0 RETURN p.name",
            "numeric": "MATCH (p:SemanticPerson) RETURN $__v0 = $__v1 AS eq",
        },
        "falkordb": {
            "in": "MATCH (p:SemanticPerson) WHERE p.score IN $__v0 RETURN p.name",
            "size": "MATCH (p:SemanticPerson) RETURN size($__v0) AS n",
            "char_length": "MATCH (p:SemanticPerson) RETURN size(p.name) AS n",
            "char_literal": "MATCH (p:SemanticPerson) RETURN size($__v0) AS n",
            "replace": "MATCH (p:SemanticPerson) RETURN replace(p.name, $__v0, $__v1) AS s",
            "replace_literal": (
                "MATCH (p:SemanticPerson) RETURN replace($__v0, $__v1, $__v2) AS s"
            ),
            "fold": "MATCH (p:SemanticPerson) RETURN $__v0 < $__v1 AS c",
            "function_order": "MATCH (p:SemanticPerson) WHERE toLower(p.name) < $__v0 RETURN p.name",
            "numeric": "MATCH (p:SemanticPerson) RETURN $__v0 = $__v1 AS eq",
        },
    }
    for dialect, statements in expected.items():
        for name, query in queries.items():
            compiled = _compile(query, dialect)
            assert compiled.statement == statements[name], f"{dialect}/{name}"
        assert _compile(queries["in"], dialect).parameters == {"__v0": [3, None]}
        assert _compile(queries["size"], dialect).parameters == {"__v0": "甲"}
        assert _compile(queries["char_literal"], dialect).parameters == {"__v0": "甲"}
        assert _compile(queries["replace"], dialect).parameters == {"__v0": "", "__v1": "x"}
        assert _compile(queries["replace_literal"], dialect).parameters == {
            "__v0": "a",
            "__v1": "",
            "__v2": "x",
        }
        assert _compile(queries["numeric"], dialect).parameters == {
            "__v0": 9007199254740993,
            "__v1": 9007199254740992.0,
        }


def test_age_start_and_end_node_emit_cypher_functions() -> None:
    p = SemanticPerson.alias("p")
    r = col("r")
    compiled = _compile(
        Query.match(p)
        .to("E", "r")
        .node(p)
        .return_(start_node=fn.start_node(r), end_node=fn.end_node(r))
    )
    assert "startNode(r) AS start_node" in compiled.statement
    assert "endNode(r) AS end_node" in compiled.statement
    assert "age_startnode" not in compiled.statement
    assert "age_endnode" not in compiled.statement
