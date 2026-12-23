"""Positive type-check module for the documented Voyager OGM model API.

This module must produce zero errors under both mypy and ty. It is not
collected by pytest; ``scripts/check_types.py`` runs the checkers over it.
"""

from __future__ import annotations

import datetime
from decimal import Decimal
from typing import TYPE_CHECKING
from uuid import UUID

from voyager_ogm import (
    ANY_LABEL,
    STAR,
    AsyncSession,
    Duration,
    Field,
    GraphNode,
    GraphRelationship,
    Mapped,
    Node,
    Query,
    Relationship,
    RelationshipFrom,
    RelationshipTo,
    Session,
    VectorProperty,
    alias,
    compile_query_from_spec,
    fn,
    ident,
    label,
    map_,
    node,
    relationship,
    selectinload,
)
from voyager_ogm._voyager_rs import AstExpr, NativeQueryBuilder
from voyager_ogm.expressions import AggregationExpr, Expression, ListCompExpr, SubqueryExpr
from voyager_ogm.loading import LoadOption
from voyager_ogm.loading import LoadOption as LoadingLoadOption
from voyager_ogm.loading import selectinload as loading_selectinload
from voyager_ogm.models import BoundField
from voyager_ogm.relationships import (
    AsyncRelationshipManager,
    RelationshipDescriptor,
    RelationshipManager,
)
from voyager_ogm.relationships import LoadOption as RelLoadOption
from voyager_ogm.relationships import selectinload as rel_selectinload

if TYPE_CHECKING:
    from typing import reveal_type

    from voyager_ogm._voyager_rs import _SelectInLoadSpec


class Person(Node):
    name: Mapped[str] = Field(primary_key=True)
    age: Mapped[int] = Field(default=0, ge=0)
    bio: Mapped[str | None] = Field(default=None)
    tags: Mapped[list[str]] = Field(default_factory=list)


class EmptyPerson(Node):
    pass


class WorksAt(Relationship, type_name="WORKS_AT"):
    since: Mapped[int] = Field(default=2024)


@node(label="Doc")
class Doc(Node):
    title: Mapped[str] = Field()
    embedding: Mapped[list[float]] = VectorProperty(dimensions=3)


@relationship(type_name="CITES")
class Cites(Relationship):
    weight: Mapped[float] = Field(default=1.0)


# Decorators on a plain class still construct and expose the typed field API.
# ``Model.alias`` is statically visible only through a Node/Relationship base
# (mypy ignores class-decorator return types); the free alias() entry point is
# typed for plain decorated classes.
@node
class PlainActor:
    name: Mapped[str] = Field(primary_key=True)


plain_actor_alias = alias(PlainActor, "pa")


class RenamedMovie(Node):
    title: Mapped[str] = Field(primary_key=True, name="movie_title")
    year: Mapped[int] = Field(default=2000, name="release_year")


renamed_alias = RenamedMovie.alias("rm")
renamed_year: BoundField[int] = renamed_alias[RenamedMovie.year]
renamed_year_class: BoundField[int] = RenamedMovie.year
renamed_alias.year.regex("^19")


def takes_expression(expr: Expression) -> None: ...


p_ent = Person(name="Alice", age=30)
p_default = Person(name="Bob")
p_default.age = 31

name_val: str = p_ent.name
age_val: int = p_ent.age
bio_val: str | None = p_ent.bio
tags_val: list[str] = p_ent.tags
alias_val: str = p_ent.alias

if TYPE_CHECKING:
    reveal_type(p_ent.name)
    reveal_type(p_ent.age)
    reveal_type(Person.age)
    reveal_type(Person.name)

p = Person.alias("p")
p2 = alias(Person, "p2")
w = WorksAt.alias("w")
d = alias(Doc, "d")
c = alias(Cites, "c")
auto_alias = Person.alias()

takes_expression(p[Person.name])
takes_expression(Person.name)
tags_comprehension = ListCompExpr("t", p[Person.tags])
map_literal = map_(
    {
        "name": p[Person.name],
        "age": p[Person.age],
        "none": None,
        "items": [1, 2],
        "nested": {"x": 1},
        "day": datetime.date(2026, 1, 2),
        "span": datetime.timedelta(days=1),
        "duration": Duration(days=1),
    }
)
map_projection = p.project("name", "age", doubled=p[Person.age] * 2)
map_projection_all = p.project("name", all_properties=True)
native_map = AstExpr.map_literal([("a", AstExpr.literal(1))])
native_projection = AstExpr.map_projection(AstExpr.ident("p"), [["prop", "name"]])
takes_expression(map_literal)
takes_expression(map_projection)
takes_expression(map_projection_all)
native_values: list[object] = [native_map, native_projection]
assert len(native_values) == 2

q_class = (
    Query.match(Person)
    .where(Person.age >= 18, Person.name.contains("Al"), Person.bio.startswith("hi"))
    .return_(Person.name, Person.age)
)
q_proxy = (
    Query.match(p)
    .to(w)
    .node(p2)
    .where(
        p[Person.age] > 21,
        p[Person.name].contains("Al"),
        w[WorksAt.since] >= 2020,
        p.age > 21,
    )
    .return_(p[Person.name], p[Person.age], w[WorksAt.since])
)
q_plain = (
    Query.match(d).to(c).node(p).where(d.title == "Paper", c.weight > 0.5).return_(d[Doc.title])
)
q_pipeline = Query.match(p).with_(p).match(p2).return_(p[Person.name], p2[Person.name])
q_wildcard = Query.match(p).with_(STAR).where(p[Person.age] > 18).return_(STAR)
q_wildcard_extra = Query.match(p).with_(STAR, age=p[Person.age]).return_(STAR, name=p[Person.name])
q_wildcard_string = Query.match(p).return_("*")
q_aggregates = (
    Query.match(p)
    .return_(
        people=p[Person.name].count(),
        unique_names=p[Person.name].count_distinct(),
        total=(p[Person.age] * 2).sum(),
        average=p[Person.age].avg(),
        youngest=p[Person.age].min(),
        oldest=p[Person.age].max(),
        names=p[Person.name].collect(),
        unique_cities=p[Person.name].collect_distinct(),
        fn_unique=fn.collect_distinct(p[Person.name]),
    )
    .order_by("total")
)
expression_aggregation: AggregationExpr = (p[Person.age] * 2).sum()
legacy_aggregation: AggregationExpr = AggregationExpr("p", "age", "count")
takes_expression(expression_aggregation)
q_union = q_class.union(q_proxy)
q_union_all = q_class.union_all(q_plain)
q_union_ordered = q_class.union(q_proxy).order_by("name").limit(5).skip(1)
label_expr = (label("Person") | label("Company")) & ~label("Archived")
q_label_node = Query.match_node("p", labels=label_expr).return_("p.name")
q_label_any = Query.match_node("p", labels=ANY_LABEL).return_("p.name")
q_label_edge = (
    Query.match_node("p", labels=["Person"])
    .to(label("KNOWS") | label("LIKES"), "r")
    .node("q", labels=["Person"])
    .return_("p.name")
)
q_label_edge_kw = (
    Query.match_node("p", labels=["Person"])
    .to(edge_type=label("KNOWS") & label("LIKES"), var="r")
    .node("q", labels=["Person"])
    .return_("p.name")
)

session = Session(dialect="cypher")
fetched = session.get(Person, "Alice")
if fetched is not None:
    fetched_age: int = fetched.age
    fetched_name: str = fetched.name

model_people: list[Person] = (
    session.query(Person).where(Person.age >= 18).order_by(Person.name).all()
)
model_person: Person | None = session.query(Person).first()
model_iterated: list[Person] = list(session.query(Person))
model_return_rows: list[dict[str, object]] = session.query(Person).return_(Person.name).all()
alias_proxy_rows: list[dict[str, object]] = session.query(p).all()
str_query_rows: list[dict[str, object]] = session.query("p").all()
none_query_rows: list[dict[str, object]] = session.query(None).all()
model_empty_rows: list[EmptyPerson] = session.query(EmptyPerson).all()

if TYPE_CHECKING:
    reveal_type(session.query(Person))
    reveal_type(session.query(p))
    reveal_type(session.query("p"))
    reveal_type(session.query(None))
    reveal_type(session.query(Query.match(p)))
    reveal_type(session.query(Person).query)
    reveal_type(session.query(Person).return_(Person.name))

async_session = AsyncSession(dialect="cypher")


async def _async_model_query_types() -> None:
    people: list[Person] = await async_session.query(Person).all()
    person: Person | None = await async_session.query(Person).first()
    raw_rows: list[dict[str, object]] = await async_session.query(Person).return_(Person.name).all()
    str_rows: list[dict[str, object]] = await async_session.query("p").all()
    none_rows: list[dict[str, object]] = await async_session.query(None).all()
    reveal_type(async_session.query(Person))
    reveal_type(async_session.query("p"))
    reveal_type(async_session.query(None))
    assert people is not None
    assert person is None or isinstance(person, Person)
    assert raw_rows is not None
    assert str_rows is not None
    assert none_rows is not None


same_person: Person = p_ent

# Procedure calls: literal arguments, pipeline chaining, and the standalone form.
q_call_standalone = Query.call("db.labels").yield_("label")
q_call_yield_alias = Query.call("db.labels").yield_("label AS l").return_("l")
q_call_pipeline = (
    Query.match("p", labels=["Person"]).call("db.labels").yield_("label").return_("p.name", "label")
)
q_call_kwargs = Query.call("db.index.fulltext.queryNodes", index="idx", query="hello")
q_call_values = Query.call(
    "apoc.coll.sum",
    1,
    2.5,
    "text",
    True,
    None,
    [1, 2],
    (1, 2),
    {"a": 1},
    datetime.date(2026, 1, 1),
    Decimal("1.5"),
    UUID("00000000-0000-0000-0000-000000000000"),
)
q_call_point = Query.call("db.labels", Duration(seconds=3600))
q_call_where = Query.call("db.labels").yield_("label").where(ident("label") != "x").return_("label")

# A pre-typed container variable (not only a literal) must be accepted.
call_nums: list[int] = [1, 2]
call_emb: list[float] = [0.5, 0.25]
call_cfg: dict[str, int] = {"k": 1}
call_pair: tuple[int, int] = (1, 2)
q_call_variables = Query.call("apoc.coll.sum", call_nums, call_emb, call_cfg, call_pair)
q_call_kwarg_variable = Query.call("db.index.fulltext.queryNodes", index=call_cfg)

# COLLECT subquery expressions and anonymous CALL subquery clauses.
collect_body: Query = Query.match("Post", variable="q").return_(title=ident("q.title"))
collect_expr: SubqueryExpr = Query.collect_subquery(collect_body)
collect_expr_fn: SubqueryExpr = fn.collect_subquery(collect_body)
q_collect = Query.match_node("p", labels=["Person"]).return_(posts=collect_expr)
q_collect_fn = Query.match_node("p", labels=["Person"]).return_(posts=collect_expr_fn)
call_imports: list[str] = ["p"]
call_batch: int = 100
call_body: Query = Query().return_(next_age=ident("p.age"))
q_call_sub = (
    Query.match_node("p", labels=["Person"])
    .call_subquery(call_body, import_vars=call_imports)
    .return_("next_age")
)

spec_compiled = compile_query_from_spec(
    {"spec_version": 1, "spec_revision": 1},
    "falkordb",
    engine="falkordb",
    engine_version="6.0.4",
)
unit_body: Query = Query.create().node(None, ["Event"])
q_call_sub_tx = Query.call_subquery(
    unit_body,
    in_transactions=True,
    batch_size=call_batch,
)

# Native selectin_relationship TypedDict contract.
native_selectin_minimal = NativeQueryBuilder()
native_selectin_minimal.selectin_relationship(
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
        "target_columns": [("id", "id"), ("name", "name")],
    }
)
native_selectin_full = NativeQueryBuilder()
native_selectin_full.selectin_relationship(
    {
        "source_variable": "src",
        "source_labels": ("Person",),
        "source_key": "id",
        "source_key_alias": "__voyager_src_key",
        "keys_param": "keys",
        "rel_type": "KNOWS",
        "direction": "undirected",
        "rel_variable": "rel",
        "target_variable": "dst",
        "target_labels": ("Person", "Employee"),
        "target_columns": [("id", "id"), ("movie_title", "title")],
        "edge_columns": [("since", "__voyager_rel_since")],
        "target_element_id_alias": "__voyager_dst_eid",
        "target_labels_alias": "__voyager_dst_labels",
        "edge_element_id_alias": "__voyager_rel_eid",
    }
)
if TYPE_CHECKING:
    typed_selectin_spec: _SelectInLoadSpec = {
        "source_variable": "src",
        "source_labels": ["Person"],
        "source_key": "id",
        "source_key_alias": "__voyager_src_key",
        "keys_param": "keys",
        "rel_type": "FOLLOWS",
        "direction": "incoming",
        "rel_variable": "rel",
        "target_variable": "dst",
        "target_labels": ["Person"],
        "target_columns": [("id", "id")],
        "edge_columns": None,
        "target_element_id_alias": None,
        "target_labels_alias": None,
        "edge_element_id_alias": None,
    }
    native_selectin_minimal.selectin_relationship(typed_selectin_spec)


# Identity map, label-set binding, and relationship identity typing.
class Employee(Person):
    __labels__ = ["Person", "Employee"]
    role: Mapped[str | None] = Field(default=None)


emp = Employee(name="Ada")
emp_labels: frozenset[str] = emp.labels
emp_class_labels: tuple[str, ...] = Employee.class_labels
emp_storage: str = Employee.storage_label
gnode_val = GraphNode(
    element_id="4:1:1", labels=frozenset({"Person", "Employee"}), properties={"name": "Ada"}
)
grel_val = GraphRelationship(element_id="5:1:1", type="WORKS_AT", properties={"since": 2024})
hydrated_emp: Employee = session.hydrate(gnode_val, model=Employee)
hydrated_any_node: Node | GraphNode = session.hydrate(gnode_val)
hydrated_rel: WorksAt = session.hydrate(grel_val, model=WorksAt)
hydrated_any_rel: Relationship | GraphRelationship = session.hydrate(grel_val)
overridden_rows: list[Employee] = session.query(Person, model=Employee).all()


# Relationship descriptor overloads, cardinality, and manager helpers.
class SocialKnows(Relationship, type_name="SOCIAL_KNOWS"):
    since: Mapped[int] = Field(default=2020)


class SocialPerson(Node):
    id: Mapped[str] = Field(primary_key=True)
    name: Mapped[str]
    friends: RelationshipTo[SocialPerson] = RelationshipTo(
        target="SocialPerson", rel_type="SOCIAL_KNOWS", model=SocialKnows
    )
    followers: RelationshipFrom[SocialPerson] = RelationshipFrom(
        target="SocialPerson", rel_type="SOCIAL_FOLLOWS"
    )
    mentor: RelationshipTo[SocialPerson] = RelationshipTo(
        target="SocialPerson", rel_type="MENTORED_BY", cardinality="one"
    )


friends_desc: RelationshipDescriptor[SocialPerson] = SocialPerson.friends
friends_to_desc: RelationshipTo[SocialPerson] = SocialPerson.friends
followers_from_desc: RelationshipFrom[SocialPerson] = SocialPerson.followers
mentor_desc: RelationshipDescriptor[SocialPerson] = SocialPerson.mentor

social_person = SocialPerson(id="sp1", name="Ada")
social_mgr: RelationshipManager[SocialPerson] | AsyncRelationshipManager[SocialPerson] = (
    social_person.friends
)
if TYPE_CHECKING:
    reveal_type(SocialPerson.friends)
    reveal_type(social_person.friends)

if isinstance(social_mgr, RelationshipManager):
    mgr_loaded: bool = social_mgr.is_loaded
    mgr_all: list[SocialPerson] = social_mgr.all(refresh=True)
    mgr_first: SocialPerson | None = social_mgr.first()
    mgr_one: SocialPerson | None = social_mgr.one()
    mgr_edges: list[tuple[SocialPerson, Relationship]] = social_mgr.with_edges()
elif isinstance(social_mgr, AsyncRelationshipManager):
    async_mgr_loaded: bool = social_mgr.is_loaded


async def _async_rel_manager_types(mgr: AsyncRelationshipManager[SocialPerson]) -> None:
    a_all: list[SocialPerson] = await mgr.all(refresh=True)
    a_first: SocialPerson | None = await mgr.first()
    a_one: SocialPerson | None = await mgr.one()
    a_edges: list[tuple[SocialPerson, Relationship]] = await mgr.with_edges()
    assert a_all is not None
    assert a_first is None or isinstance(a_first, SocialPerson)
    assert a_one is None or isinstance(a_one, SocialPerson)
    assert a_edges is not None


# Eager loading (selectinload / LoadOption / BoundQuery.options).
opt_desc: LoadOption[Node, SocialPerson] = selectinload(SocialPerson.friends, batch_size=500)
opt_str: LoadOption[Node, Node] = selectinload("friends.followers")
opt_chained: LoadOption[Node, SocialPerson] = opt_desc.selectinload(SocialPerson.followers)
opt_chained_str: LoadOption[Node, Node] = opt_desc.selectinload("mentor", batch_size=10)
opt_loading: LoadingLoadOption[Node, SocialPerson] = loading_selectinload(SocialPerson.friends)
opt_rel: RelLoadOption[Node, SocialPerson] = rel_selectinload(SocialPerson.friends)
eager_people: list[SocialPerson] = (
    session.query(SocialPerson)
    .options(opt_desc, opt_str, opt_chained, opt_chained_str, opt_loading, opt_rel)
    .where(SocialPerson.name == "Ada")
    .all()
)
eager_first: SocialPerson | None = (
    session.query(SocialPerson).options(selectinload(SocialPerson.mentor)).first()
)


async def _async_eager_types() -> None:
    async_eager_all: list[SocialPerson] = (
        await async_session.query(SocialPerson)
        .options(selectinload(SocialPerson.friends).selectinload("followers"))
        .all()
    )
    async_eager_first: SocialPerson | None = (
        await async_session.query(SocialPerson).options(selectinload(SocialPerson.mentor)).first()
    )
    assert async_eager_all is not None
    assert async_eager_first is None or isinstance(async_eager_first, SocialPerson)
