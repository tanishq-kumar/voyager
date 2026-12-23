"""Tests for the rule-based AST Query Optimizer & Predicate Pushdown Pass."""

import pytest
from voyager_ogm import Field, Mapped, Node, Query, node, relationship


@node(label="Person")
class Person:
    name: Mapped[str] = Field()
    age: Mapped[int] = Field()
    city: Mapped[str] = Field(default="London")


@relationship(type_name="WORKS_AT")
class WorksAt:
    since: Mapped[int] = Field(default=2020)


@node(label="Company")
class Company:
    name: Mapped[str] = Field()
    industry: Mapped[str] = Field(default="Tech")


def test_optimizer_predicate_pushdown_single_node():
    """Verify single-node equality filters are hoisted into inline property maps."""
    p = Person.alias("p")
    query = Query.match(p).where(p.city == "New York").return_(p.name).optimize()

    compiled = query.compile("cypher")
    assert "(p:Person {city: $__v0})" in compiled.statement
    assert "WHERE" not in compiled.statement
    assert compiled.parameters == {"__v0": "New York"}


def test_optimizer_compile_flag_pushdown():
    """Verify compile(optimize=True) parameter works equivalently."""
    p = Person.alias("p")
    query = Query.match(p).where(p.city == "Berlin").return_(p.name)

    # Without optimize: explicit opt-out preserves standard WHERE clause
    unopt = query.compile("cypher", optimize=False)
    assert "WHERE" in unopt.statement
    assert "{city:" not in unopt.statement

    # Default compile() and optimize=True both produce inlined property map
    default_opt = query.compile("cypher")
    assert "(p:Person {city: $__v0})" in default_opt.statement
    assert "WHERE" not in default_opt.statement
    assert default_opt.parameters == {"__v0": "Berlin"}

    opt = query.compile("cypher", optimize=True)
    assert opt.statement == default_opt.statement
    assert opt.parameters == default_opt.parameters


def test_optimizer_multi_hop_pushdown():
    """Verify pushdown across multi-hop node patterns."""
    p = Person.alias("p")
    w = WorksAt.alias("w")
    c = Company.alias("c")

    query = (
        Query.match(p)
        .to(w)
        .node(c)
        .where(p.city == "Tokyo", c.name == "Acme Corp", p.age >= 21)
        .return_(p.name, company_name=c.name)
        .optimize()
    )

    compiled = query.compile("cypher")
    assert "(p:Person {city: $__v0})" in compiled.statement
    assert "(c:Company {name: $__v1})" in compiled.statement
    assert "WHERE p.age >= $__v2" in compiled.statement
    assert compiled.parameters == {"__v0": "Tokyo", "__v1": "Acme Corp", "__v2": 21}


def test_optimizer_iso_gql_pushdown():
    """Verify ISO GQL syntax compatibility with optimized inlined property maps."""
    p = Person.alias("p")
    query = Query.match(p).where(p.city == "Paris").return_(p.name).optimize()

    compiled = query.compile("iso_gql")
    assert "(p:Person {city: $__v0})" in compiled.statement
    assert "WHERE" not in compiled.statement


def test_optimizer_optimization_levels():
    """Verify optimization levels: None, Standard, Aggressive."""
    p = Person.alias("p")
    query = Query.match(p).where(p.city == "London").return_(p.name)

    # None: unoptimized
    res_none = query.compile("cypher", optimize=True, optimization_level="none")
    assert "WHERE" in res_none.statement

    # Standard: hoisted
    res_std = query.compile("cypher", optimize=True, optimization_level="standard")
    assert "{city: $__v0}" in res_std.statement


def test_sql_pgq_rejects_mutations():
    """Verify SQL:2023 PGQ rejects mutations with an informative error."""
    p = Person.alias("p")
    p.name = "Alice"
    query = Query.create(p)

    with pytest.raises(ValueError, match="DML mutations"):
        query.compile("sql_pgq")


def test_optimizer_branching_patterns_pushdown():
    """Verify pushdown stays within the MATCH that owns the WHERE."""
    p = Person.alias("p")
    w = WorksAt.alias("w")
    c = Company.alias("c")
    p2 = Person.alias("p2")

    query = (
        Query.match(p)
        .to(w)
        .node(c)
        .match(p)
        .to(w)
        .node(p2)
        .where(
            p.city == "London",
            c.name == "Acme Corp",
            p2.city == "Paris",
            p.age >= 30,
        )
        .return_(p.name, company=c.name, colleague=p2.name)
        .optimize()
    )

    compiled = query.compile("cypher")
    # Only p2 is bound by the MATCH that owns the WHERE; p and c are bound earlier.
    assert "(p2:Person {city: $" in compiled.statement
    assert "(p:Person {city: $" not in compiled.statement
    assert "(c:Company {name: $" not in compiled.statement
    assert "p.city = $" in compiled.statement
    assert "c.name = $" in compiled.statement
    # Range inequality is safely kept in WHERE clause
    assert "p.age >= $" in compiled.statement


def test_optimizer_with_functions_and_rich_expressions():
    """Verify optimizer correctly partitions constant property equalities from function & rich expressions."""
    from voyager_ogm import case, fn

    p = Person.alias("p")
    w = WorksAt.alias("w")
    c = Company.alias("c")

    query = (
        Query.match(p)
        .to(w)
        .node(c)
        .where(
            c.name == "Acme Corp",  # Pushdown eligible -> hoisted to {name: $__v0}
            fn.to_upper(p.name) == "ALICE",  # Function call -> MUST stay in WHERE
            (p.age + 5) >= 30,  # Arithmetic expr -> MUST stay in WHERE
        )
        .return_(
            name=fn.to_upper(p.name),
            future_age=p.age + 5,
            tier=case().when(p.age >= 40, "Senior").else_("Junior"),
        )
        .optimize()
    )

    compiled = query.compile("cypher")
    # 1. Company name is hoisted into inline pattern map
    assert "(c:Company {name: $__v0})" in compiled.statement
    # 2. Function condition is preserved in WHERE
    assert "toUpper(p.name) = $__v1" in compiled.statement
    # 3. Arithmetic condition is preserved in WHERE
    assert (
        "(p.age + $__v2) >= $__v3" in compiled.statement
        or "p.age + $__v2 >= $__v3" in compiled.statement
    )
    # 4. Inlined pattern MUST NOT contain invalid syntax like {name: toUpper(...)}
    assert "{name: toUpper" not in compiled.statement


def test_optimizer_anti_optimizations_and_safety_guards():
    """Verify optimizer refuses to apply unsafe transformations (anti-optimizations)."""
    p1 = Person.alias("p1")
    p2 = Person.alias("p2")

    # Guard 1: Cross-variable equality (p1.city == p2.city) MUST NOT be hoisted into property maps
    q1 = (
        Query.match(p1)
        .match(p2)
        .where(p1.city == p2.city, p2.name == "Alice")
        .return_(p1.name, p2.name)
        .optimize()
    )
    compiled1 = q1.compile("cypher")
    assert "(p2:Person {name: $__v0})" in compiled1.statement
    assert "WHERE p1.city = p2.city" in compiled1.statement
    assert "{city: p2.city}" not in compiled1.statement

    # Guard 2: OPTIONAL MATCH WHERE clauses referencing non-optional outer variables MUST NOT be hoisted
    # into the main MATCH, as doing so would alter left-outer-join NULL production semantics
    q2 = (
        Query.match(p1)
        .optional_match(p2)
        .where(p1.city == "Berlin")
        .return_(p1.name, p2.name)
        .optimize()
    )
    compiled2 = q2.compile("cypher")
    assert "WHERE p1.city = $__v0" in compiled2.statement
    assert "(p1:Person {city:" not in compiled2.statement


def test_optimizer_rhs_functions_over_parameters_hoisting():
    """Verify functions evaluated on parameters/literals (RHS) ARE hoisted into pattern maps."""
    from voyager_ogm import fn

    p = Person.alias("p")
    # p.city == fn.to_upper("london") -> (p:Person {city: toUpper($__v0)})
    q = Query.match(p).where(p.city == fn.to_upper("london")).return_(p.name).optimize()

    compiled = q.compile("cypher")
    assert "(p:Person {city: toUpper($__v0)})" in compiled.statement
    assert "WHERE" not in compiled.statement
    assert compiled.parameters == {"__v0": "london"}


def test_optimizer_constant_folding_in_python_queries():
    """Verify constant folding across arithmetic expressions and partial reassociation in Python SDK."""
    from voyager_ogm import lit

    p = Person.alias("p")
    # p.age == (lit(10) + lit(20)) -> 30
    q = Query.match(p).where(p.age == (lit(10) + lit(20))).return_(p.name).optimize()
    compiled = q.compile("cypher")
    assert "(p:Person {age: $__v0})" in compiled.statement
    assert compiled.parameters == {"__v0": 30}
    assert "WHERE" not in compiled.statement

    # Partial reassociation: (p.age + 10) + 20 > 50 -> (p.age + 30) > 50
    q2 = Query.match(p).where(((p.age + 10) + 20) > 50).return_(p.name).optimize()
    compiled2 = q2.compile("cypher")
    assert "(p.age + $__v0) > $__v1" in compiled2.statement
    assert compiled2.parameters["__v0"] == 30
    assert compiled2.parameters["__v1"] == 50


def test_optimizer_linear_clauses_and_mutation_tracking():
    """Verify that linear clauses (LET/FILTER), mutations, and path variables are properly tracked and optimized."""
    from voyager_ogm import fn, lit

    # 1. Constant folding and variable tracking in LET and FILTER
    n = Node.alias("_n0")
    q = (
        Query.match(n)
        .let_(total=lit(10) + lit(20))
        .filter_(n.age > lit(5) * lit(4))
        .return_("total")
        .optimize(level="aggressive")
    )
    c_gql = q.compile("iso_gql")
    assert c_gql.parameters["__v0"] == 30
    assert c_gql.parameters["__v1"] == 20
    assert "MATCH (_n0:Node)" in c_gql.statement  # _n0 tracked in filter_, NOT pruned
    assert "LET total = $__v0" in c_gql.statement
    assert "FILTER _n0.age > $__v1" in c_gql.statement

    # 2. Variable tracking in CREATE mutation
    n_mut = Node.alias("_n0")
    q_mut = (
        Query.match(n_mut)
        .create()
        .node("p", labels=["LivePerson"])
        .to("OWNED_BY")
        .node(n_mut)
        .optimize(level="aggressive")
    )
    c_cypher = q_mut.compile("cypher")
    assert "MATCH (_n0:Node)" in c_cypher.statement  # _n0 tracked in create, NOT pruned
    assert "CREATE (p:LivePerson)-[:OWNED_BY]->(_n0:Node)" in c_cypher.statement

    # 3. Path variable pruning (unreferenced vs referenced in LET)
    q_unref = (
        Query.match()
        .trail("_p0")
        .node("a", labels=["Person"])
        .to("KNOWS")
        .node("b", labels=["Person"])
        .return_("a.name")
        .optimize(level="aggressive")
    )
    assert "_p0 =" not in q_unref.compile("iso_gql").statement

    q_ref = (
        Query.match()
        .trail("_p0")
        .node("a", labels=["Person"])
        .to("KNOWS")
        .node("b", labels=["Person"])
        .let_(len_p=fn.path_length("_p0"))
        .return_("len_p")
        .optimize(level="aggressive")
    )
    assert "_p0 = TRAIL" in q_ref.compile("iso_gql").statement


def test_compile_defaults_standard_and_spec_opt_out():
    """Verify VoyagerConfig and compile_query_from_spec default to Standard and allow opt-out."""
    from voyager_ogm._voyager_rs import compile_query_from_spec
    from voyager_ogm.config import VoyagerConfig, get_config

    assert get_config().optimize is True
    assert VoyagerConfig().optimize is True

    spec = (
        Query.match(Person.alias("p"))
        .where(Person.alias("p").city == "Paris")
        .return_(Person.alias("p").name)
        .to_spec()
    )

    compiled_default = compile_query_from_spec(spec, "cypher")
    assert "(p:Person {city: $__v0})" in compiled_default["statement"]
    assert "WHERE" not in compiled_default["statement"]

    compiled_opt_out = compile_query_from_spec(spec, "cypher", optimize=False)
    assert "WHERE p.city = $__v0" in compiled_opt_out["statement"]
    assert "{city:" not in compiled_opt_out["statement"]


def test_query_to_spec_returns_query_spec_v1_document():
    """Query.to_spec() returns a Query Spec v1 dict and keeps the native builder private."""
    from voyager_ogm._voyager_rs import NativeQueryBuilder, compile_query_from_spec

    p = Person.alias("p")
    query = Query.match(p).where(p.city == "Paris").return_(p.name)

    spec = query.to_spec()
    assert isinstance(spec, dict)
    assert spec == query.to_spec_dict()
    assert spec["spec_version"] == 1
    assert isinstance(query._to_native_builder(), NativeQueryBuilder)

    compiled = compile_query_from_spec(spec, "cypher", optimize=False)
    unoptimized = query.compile("cypher", optimize=False)
    assert compiled["statement"] == unoptimized.statement
    assert compiled["parameters"] == unoptimized.parameters


def test_invalid_optimization_level_raises_coded_error():
    """Verify an unknown optimiser level fails instead of silently falling back to standard."""
    from voyager_ogm import compile_query_from_spec
    from voyager_ogm.errors import VoyagerError

    p = Person.alias("p")
    query = Query.match(p).return_(p.name)

    with pytest.raises(VoyagerError) as fluent_exc:
        query.optimize("bogus").compile("cypher")
    assert fluent_exc.value.code == "INVALID_INPUT"

    with pytest.raises(VoyagerError) as compile_exc:
        query.compile("cypher", optimization_level="minimal")
    assert compile_exc.value.code == "INVALID_INPUT"

    with pytest.raises(VoyagerError) as spec_exc:
        compile_query_from_spec(query.to_spec(), "cypher", optimization_level="bogus")
    assert spec_exc.value.code == "INVALID_INPUT"


def test_compile_unknown_dialect_coded_error():
    """Verify every Python compile entry point raises coded UNSUPPORTED_DIALECT errors."""
    from voyager_ogm._voyager_rs import AstExpr, NativeQueryBuilder, compile_query_from_spec
    from voyager_ogm.errors import VoyagerError

    p = Person.alias("p")
    q = Query.match(p).return_(p.name)

    with pytest.raises(VoyagerError) as q_exc:
        q.compile("mongodb")
    assert q_exc.value.code == "UNSUPPORTED_DIALECT"

    b = NativeQueryBuilder()
    b.match()
    b.node("p", ["Person"])
    b.return_()
    b.select_expr(AstExpr.prop("p", "name"), None)
    with pytest.raises(VoyagerError) as b_exc:
        b.compile("mongodb")
    assert b_exc.value.code == "UNSUPPORTED_DIALECT"

    with pytest.raises(VoyagerError) as s_exc:
        compile_query_from_spec(q.to_spec(), "mongodb")
    assert s_exc.value.code == "UNSUPPORTED_DIALECT"
    assert str(q_exc.value) == str(b_exc.value) == str(s_exc.value)
