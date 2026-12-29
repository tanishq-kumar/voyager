"""Offline tests for ``CompiledQuery.for_psycopg()``.

The helper must return exactly the ``(statement, parameters)`` pair that
``PostgresBridge`` hands to a psycopg cursor for the same compiled query, so a
direct psycopg user never has to re-implement AGE percent escaping or SQL/PGQ
placeholder rewriting.
"""

from __future__ import annotations

import json
from collections.abc import Mapping
from typing import Any
from unittest.mock import MagicMock

import pytest
from voyager_ogm import (
    CompiledQuery,
    Field,
    Mapped,
    MockBridge,
    Node,
    Query,
    Session,
    param,
)
from voyager_ogm.bridge import PostgresBridge
from voyager_ogm.errors import VoyagerError, VoyagerQueryWarning


class HelperPerson(Node):
    __label__ = "Zz615HelperPerson"

    name: Mapped[str] = Field()
    age: Mapped[int] = Field()


def _bridge(dialect: str) -> PostgresBridge:
    return PostgresBridge(MagicMock(), dialect=dialect)


def _assert_matches_bridge(
    compiled: Any,
    dialect: str,
    parameters: Mapping[str, object] | None = None,
) -> tuple[str, Any]:
    merged = {**compiled.parameters, **(parameters or {})}
    statement, params = _bridge(dialect)._format_pgq_statement(compiled.statement, merged)
    # The bridge calls ``cursor.execute(stmt, params or None)``; the helper
    # returns the same value psycopg receives for a statement with no parameters.
    assert compiled.for_psycopg(parameters) == (statement, params or None)
    return statement, params or None


def test_for_psycopg_matches_bridge_for_age_modulo() -> None:
    """AGE modulo is doubled for psycopg while the outer agtype placeholder stays one ``%s``."""
    person = HelperPerson.alias("p")
    compiled = (
        Query.match(person)
        .where(person.age % 4 == 1)
        .return_(person.name, person.age)
        .compile("age", graph_name="age_graph")
    )

    statement, params = _assert_matches_bridge(compiled, "age")

    assert "p.age %% $__v0" in statement
    assert statement.endswith('$$, %s) AS ("name" agtype, "age" agtype)')
    assert json.loads(params[0]) == {"__v0": 4, "__v1": 1}


def test_for_psycopg_binds_percent_and_percent_s_values_without_rewriting() -> None:
    """Parameter values containing ``%`` or ``%s`` are bound, never escaped as SQL text."""
    person = HelperPerson.alias("p")
    compiled = (
        Query.match(person)
        .where(person.name == "pct%fmt%s")
        .return_(person.name)
        .compile("age", graph_name="age_graph")
    )

    statement, params = _assert_matches_bridge(compiled, "age")

    assert "pct%fmt%s" not in statement
    assert json.loads(params[0]) == {"__v0": "pct%fmt%s"}


def test_for_psycopg_keeps_pagination_and_modulo_together() -> None:
    """Pagination text is kept and the where-clause ``%`` is escaped once."""
    person = HelperPerson.alias("p")
    compiled = (
        Query.match(person)
        .where(person.age % 4 == 1)
        .return_(person.name, person.age)
        .skip(1)
        .limit(2)
        .compile("age", graph_name="age_graph")
    )

    statement, params = _assert_matches_bridge(compiled, "age")

    assert "SKIP 1 LIMIT 2" in statement
    assert "p.age %% $__v0" in statement
    assert json.loads(params[0]) == {"__v0": 4, "__v1": 1}


def test_for_psycopg_without_parameters_returns_the_statement_and_none() -> None:
    """A query with no bound parameters keeps its text and returns ``None`` for psycopg."""
    person = HelperPerson.alias("p")
    compiled = Query.match(person).return_(person.name).compile("age", graph_name="age_graph")

    statement, params = _assert_matches_bridge(compiled, "age")

    assert statement == compiled.statement
    assert "%s" not in statement
    assert params is None


def test_for_psycopg_sql_pgq_without_parameters_returns_the_statement_and_none() -> None:
    """A SQL/PGQ modulo projection with no parameters keeps ``%`` and returns ``None``."""
    person = HelperPerson.alias("p")
    compiled = (
        Query.match(person)
        .return_(person.name, remainder=(person.age % person.age))
        .compile("sql_pgq", graph_name="g")
    )

    statement, params = _assert_matches_bridge(compiled, "sql_pgq")

    assert statement == compiled.statement
    assert "%" in statement
    assert "%s" not in statement
    assert params is None


def test_for_psycopg_handles_none_parameter_map() -> None:
    """A hand-built ``CompiledQuery(parameters=None)`` does not leak a raw ``TypeError``."""
    compiled = CompiledQuery(statement="SELECT 1", parameters=None, dialect="sql_pgq")

    assert compiled.for_psycopg() == ("SELECT 1", None)


def test_for_psycopg_matches_bridge_for_sql_pgq() -> None:
    """SQL/PGQ ``$name`` placeholders become ``%s`` and modulo is doubled."""
    person = HelperPerson.alias("p")
    compiled = (
        Query.match(person)
        .where(person.age % 4 == 1)
        .return_(person.name, person.age)
        .compile("sql_pgq", graph_name="g")
    )

    statement, params = _assert_matches_bridge(compiled, "sql_pgq")

    assert statement == (
        'SELECT * FROM GRAPH_TABLE (g MATCH ("p" IS "Zz615HelperPerson") '
        'WHERE ("p"."age" %% %s) = %s COLUMNS ("p"."name", "p"."age"))'
    )
    assert params == [4, 1]


def test_for_psycopg_merges_runtime_param_in_age_where() -> None:
    """A ``param()`` value passed to the helper reaches the AGE agtype map."""
    person = HelperPerson.alias("p")
    compiled = (
        Query.match(person)
        .where(person.age > param("min"))
        .return_(person.name)
        .compile("age", graph_name="age_graph")
    )
    assert compiled.parameters == {}

    statement, params = _assert_matches_bridge(compiled, "age", {"min": 15})

    assert "$min" in statement
    assert json.loads(params[0]) == {"min": 15}


def test_for_psycopg_merges_runtime_param_in_sql_pgq_where() -> None:
    """A ``param()`` value passed to the helper is rewritten to a ``%s`` binding."""
    person = HelperPerson.alias("p")
    compiled = (
        Query.match(person)
        .where(person.age > param("min"))
        .return_(person.name)
        .compile("sql_pgq", graph_name="g")
    )

    statement, params = _assert_matches_bridge(compiled, "sql_pgq", {"min": 15})

    assert "$min" not in statement
    assert "%s" in statement
    assert params == [15]


def test_for_psycopg_merges_parameterized_age_pagination() -> None:
    """Parameterized ``SKIP``/``LIMIT`` values reach the AGE agtype map."""
    person = HelperPerson.alias("p")
    compiled = (
        Query.match(person)
        .return_(person.name)
        .order_by(person.name)
        .skip(param("off"))
        .limit(param("lim"))
        .compile("age", graph_name="age_graph")
    )

    statement, params = _assert_matches_bridge(compiled, "age", {"off": 1, "lim": 2})

    assert "SKIP $off LIMIT $lim" in statement
    assert json.loads(params[0]) == {"off": 1, "lim": 2}


def test_for_psycopg_merges_parameterized_sql_pgq_pagination() -> None:
    """Parameterized ``SKIP``/``LIMIT`` values become positional bindings."""
    person = HelperPerson.alias("p")
    compiled = (
        Query.match(person)
        .return_(person.name)
        .order_by(person.name)
        .skip(param("off"))
        .limit(param("lim"))
        .compile("sql_pgq", graph_name="g")
    )

    statement, params = _assert_matches_bridge(compiled, "sql_pgq", {"off": 1, "lim": 2})

    assert "LIMIT %s OFFSET %s" in statement
    assert params == [2, 1]


@pytest.mark.parametrize("dialect", ["age", "sql_pgq"])
def test_for_psycopg_rejects_missing_runtime_parameter(dialect: str) -> None:
    """A referenced ``param()`` with no value raises ``INVALID_INPUT`` instead of ``'{}'``."""
    person = HelperPerson.alias("p")
    compiled = (
        Query.match(person)
        .where(person.age > param("min"))
        .return_(person.name)
        .compile(dialect, graph_name="age_graph" if dialect == "age" else "g")
    )

    with pytest.raises(VoyagerError) as excinfo:
        compiled.for_psycopg()

    assert excinfo.value.code == "INVALID_INPUT"
    assert "$min" in str(excinfo.value)


def test_for_psycopg_runtime_value_overrides_compiled_parameter() -> None:
    """A runtime value wins over a named parameter collision, while __v is refused."""
    from voyager_ogm.query import CompiledQuery

    person = HelperPerson.alias("p")
    base_compiled = (
        Query.match(person)
        .where(person.age > 3)
        .return_(person.name)
        .compile("sql_pgq", graph_name="g")
    )
    gen_name = next(iter(base_compiled.parameters))
    with pytest.raises(VoyagerError) as excinfo:
        base_compiled.for_psycopg({gen_name: 10})
    assert excinfo.value.code == "INVALID_INPUT"

    compiled = CompiledQuery(
        statement=base_compiled.statement.replace(f"${gen_name}", "$min_age"),
        parameters={"min_age": 3},
        dialect="sql_pgq",
    )
    with pytest.warns(VoyagerQueryWarning, match="RUNTIME_PARAM_KEY_COLLISION"):
        statement, params = _assert_matches_bridge(compiled, "sql_pgq", {"min_age": 10})

    assert "%s" in statement
    assert params == [10]


@pytest.mark.parametrize(
    ("dialect", "statement"),
    [
        (
            "age",
            "SELECT * FROM cypher('g', $$ RETURN $x $$, %s) AS (v agtype) WHERE v = 'a\\''",
        ),
        ("sql_pgq", "SELECT 'a\\'' AS s, $x AS v"),
    ],
)
def test_for_psycopg_standard_conforming_strings_changes_lexing(
    dialect: str, statement: str
) -> None:
    """``\\'`` closes the string only when ``standard_conforming_strings`` is off."""
    compiled = CompiledQuery(statement=statement, parameters={"x": 1}, dialect=dialect)

    formatted, params = compiled.for_psycopg(standard_conforming_strings=False)
    assert "a\\'" in formatted
    if dialect == "age":
        assert formatted == statement
        assert params == (json.dumps({"x": 1}),)
    else:
        assert formatted == "SELECT 'a\\'' AS s, %s AS v"
        assert params == [1]

    with pytest.raises(VoyagerError) as excinfo:
        compiled.for_psycopg(standard_conforming_strings=True)

    assert excinfo.value.code == "UNTERMINATED_QUERY_TEXT"


def test_session_preparation_normalizes_none_parameters_for_age_body_check() -> None:
    """A hand-built AGE ``CompiledQuery(parameters=None)`` raises ``INVALID_INPUT``."""
    session = Session(MockBridge(), dialect="age")
    compiled = CompiledQuery(
        statement="SELECT * FROM cypher('g', $$ RETURN $min $$, %s) AS (v agtype)",
        parameters=None,
        dialect="age",
    )
    try:
        with pytest.raises(VoyagerError) as excinfo:
            session._prepare_execution(compiled)
    finally:
        session.close()

    assert excinfo.value.code == "INVALID_INPUT"
    assert "$min" in str(excinfo.value)


@pytest.mark.parametrize(
    ("alias", "engine"),
    [
        ("apache_age", "age"),
        ("postgres_age", "age"),
        ("AGE", "age"),
        ("pgq", "postgres"),
        ("sql", "postgres"),
    ],
)
def test_for_psycopg_accepts_dialect_aliases(alias: str, engine: str) -> None:
    """Every dialect spelling the compiler accepts for AGE or SQL/PGQ is supported."""
    person = HelperPerson.alias("p")
    compiled = (
        Query.match(person)
        .where(person.age % 3 == 0)
        .return_(person.name)
        .compile(alias, graph_name="age_graph" if engine == "age" else "g")
    )

    statement, params = _assert_matches_bridge(compiled, engine)

    assert "%s" in statement
    assert params


@pytest.mark.parametrize("dialect", ["cypher", "cypher_25", "iso_gql", "duckpgq"])
def test_for_psycopg_rejects_non_postgres_dialects(dialect: str) -> None:
    """A non-PostgreSQL compiled dialect raises a coded error that names the dialect."""
    person = HelperPerson.alias("p")
    compiled = Query.match(person).return_(person.name).compile(dialect)

    with pytest.raises(VoyagerError) as excinfo:
        compiled.for_psycopg()

    assert excinfo.value.code == "UNSUPPORTED_DIALECT"
    assert excinfo.value.context.get("reason") == "unsupported_feature"
    assert compiled.dialect is not None
    assert compiled.dialect in str(excinfo.value)


def test_for_psycopg_requires_a_dialect_on_hand_built_queries() -> None:
    """A hand-built CompiledQuery without a dialect raises instead of guessing."""
    compiled = CompiledQuery(statement="SELECT 1", parameters={})

    with pytest.raises(VoyagerError) as excinfo:
        compiled.for_psycopg()

    assert excinfo.value.code == "UNSUPPORTED_DIALECT"
    assert excinfo.value.context.get("reason") == "unknown_dialect"
