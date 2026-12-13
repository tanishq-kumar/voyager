"""First-class wildcard projections (`WITH *` / `RETURN *`) in the Python API."""

import pytest
from voyager_ogm import (
    STAR,
    Field,
    Mapped,
    Query,
    VoyagerError,
    WildcardExpr,
    col,
    compile_query_from_spec,
    node,
    wildcard,
)
from voyager_ogm.expressions import Expression, FunctionExpr, ListLiteralExpr


@node(label="Person")
class Person:
    name: Mapped[str] = Field()
    age: Mapped[int] = Field()


def test_star_is_an_exported_wildcard_singleton() -> None:
    assert isinstance(STAR, WildcardExpr)
    assert not isinstance(STAR, Expression)
    assert wildcard() is STAR
    assert STAR.to_spec() == ("wildcard",)


def test_return_wildcard_compiles() -> None:
    p = Person.alias("p")
    compiled = Query.match(p).return_(STAR).compile("cypher")
    assert compiled.statement == "MATCH (p:Person) RETURN *"
    assert [column.name for column in compiled.columns] == ["p"]


def test_with_wildcard_extra_and_return_wildcard_compile() -> None:
    p = Person.alias("p")
    compiled = (
        Query.match(p)
        .with_(STAR, age=p.age)
        .where(p.age > 21)
        .return_(STAR, name=p.name)
        .compile("cypher")
    )
    assert "WITH *, p.age AS age WHERE p.age > $__v0" in compiled.statement
    assert compiled.statement.endswith("RETURN *, p.name AS name")
    assert [column.name for column in compiled.columns] == ["age", "p", "name"]


def test_bare_star_string_is_the_same_wildcard() -> None:
    p = Person.alias("p")
    from_star = Query.match(p).return_(STAR).compile("cypher").statement
    from_string = Query.match(p).return_("*").compile("cypher").statement
    assert from_string == from_star


def test_wildcard_spec_round_trip_replaces_legacy_star_spellings() -> None:
    p = Person.alias("p")
    spec = Query.match(p).with_(STAR).return_(STAR).to_spec_dict()
    assert spec["with_clauses"][0]["projections"] == [["wildcard"]]
    assert spec["projections"] == [["wildcard"]]

    from_default = Query.match(p).with_(STAR).return_(STAR).to_spec_dict()
    assert from_default["projections"] == [["wildcard"]]

    legacy = {
        "spec_version": 1,
        "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
        "projections": [["expr", ["ident", "*"], None]],
    }
    compiled = compile_query_from_spec(legacy, "cypher")
    assert compiled["statement"] == Query.match(p).return_(STAR).compile("cypher").statement


def test_wildcard_rejects_alias_and_duplicates() -> None:
    p = Person.alias("p")
    with pytest.raises(VoyagerError) as alias_error:
        Query.match(p).return_(star=STAR).compile("cypher")
    assert alias_error.value.code == "INVALID_CLAUSE"

    with pytest.raises(VoyagerError) as aliased_wrapper_error:
        Query.match(p).return_(STAR.as_("star"))
    assert aliased_wrapper_error.value.code == "INVALID_CLAUSE"

    with pytest.raises(VoyagerError) as duplicate_error:
        Query.match(p).return_(STAR, STAR).compile("cypher")
    assert duplicate_error.value.code == "INVALID_CLAUSE"


def test_wildcard_dialect_support() -> None:
    p = Person.alias("p")
    query = Query.match(p).return_(STAR)

    assert query.compile("cypher_25").statement == "MATCH (p:Person) RETURN *"
    assert query.compile("falkordb").statement == "MATCH (p:Person) RETURN *"
    assert query.compile("iso_gql").statement == "MATCH (p:Person) RETURN *"

    with pytest.raises(VoyagerError) as age_error:
        query.compile("age")
    assert age_error.value.code == "UNSUPPORTED_FEATURE"

    assert "WITH *" in with_(STAR).compile("age").statement

    for dialect in ("sql_pgq", "duck_pgq"):
        with pytest.raises(VoyagerError) as error:
            query.compile(dialect)
        assert error.value.code == "UNSUPPORTED_FEATURE"


def with_(star: WildcardExpr) -> Query:
    p = Person.alias("p")
    return Query.match(p).with_(star).return_(p.name)


def test_star_is_rejected_in_expression_and_aggregate_positions() -> None:
    p = Person.alias("p")

    with pytest.raises(VoyagerError) as comparison_error:
        Query.match(p).return_(p.age > STAR)
    assert comparison_error.value.code == "INVALID_CLAUSE"
    assert "wildcard cannot be used as an expression" in str(comparison_error.value)

    with pytest.raises(VoyagerError) as aggregation_error:
        Query.match(p).return_(("agg", STAR, "count", "c"))
    assert aggregation_error.value.code == "INVALID_CLAUSE"
    assert "wildcard cannot be used as an expression" in str(aggregation_error.value)

    with pytest.raises(VoyagerError) as function_error:
        FunctionExpr("size", [STAR])
    assert function_error.value.code == "INVALID_CLAUSE"
    assert "wildcard cannot be used as an expression" in str(function_error.value)


def test_star_has_identity_hash_and_equality_stays_an_expression() -> None:
    assert hash(STAR) == object.__hash__(STAR)
    assert {STAR: "wildcard"}[STAR] == "wildcard"
    # Equality keeps the other expressions' predicate meaning, and the wildcard
    # cannot be an expression, so use `is` for identity checks.
    with pytest.raises(VoyagerError) as equality_error:
        _ = STAR == STAR
    assert equality_error.value.code == "INVALID_CLAUSE"
    assert STAR is wildcard()


def test_star_in_an_expr_tuple_and_list_literal_raises_the_coded_error() -> None:
    p = Person.alias("p")
    with pytest.raises(VoyagerError) as tuple_error:
        Query.match(p).return_(("expr", STAR))
    assert tuple_error.value.code == "INVALID_CLAUSE"
    assert "wildcard cannot be used as an expression" in str(tuple_error.value)

    with pytest.raises(VoyagerError) as list_error:
        ListLiteralExpr([STAR])
    assert list_error.value.code == "INVALID_CLAUSE"
    assert "wildcard cannot be used as an expression" in str(list_error.value)


def test_wildcard_extras_compare_the_emitted_column_name() -> None:
    p = Person.alias("p")

    dotted = Query.match(p).return_(STAR, col("p.age")).compile("cypher")
    assert dotted.statement == "MATCH (p:Person) RETURN *, p.age"
    assert [column.name for column in dotted.columns] == ["p", "p.age"]

    named = Person.alias("name")
    carried = Query.match(p).match(named).return_(STAR, p.name).compile("cypher")
    assert carried.statement == "MATCH (p:Person) MATCH (name:Person) RETURN *, p.name"
    assert [column.name for column in carried.columns] == ["name", "p", "p.name"]

    with pytest.raises(VoyagerError) as aliased_error:
        Query.match(p).return_(STAR, p.name.as_("p")).compile("cypher")
    assert aliased_error.value.code == "INVALID_CLAUSE"
    assert "duplicate output column 'p'" in str(aliased_error.value)

    with pytest.raises(VoyagerError) as bare_error:
        Query.match(p).return_(STAR, p).compile("cypher")
    assert bare_error.value.code == "INVALID_CLAUSE"
    assert "duplicate output column 'p'" in str(bare_error.value)
