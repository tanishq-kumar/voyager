"""Negative type-check module for the documented Voyager OGM model API.

Every line marked ``# expect-error`` must produce at least one error under both
mypy and ty. ``scripts/check_types.py`` verifies each marker.
"""

from __future__ import annotations

from typing import TYPE_CHECKING

from voyager_ogm import (
    STAR,
    Field,
    Mapped,
    Node,
    Query,
    RelationshipTo,
    Session,
    VectorProperty,
    compile_query_from_spec,
    fn,
    label,
    selectinload,
)
from voyager_ogm._voyager_rs import NativeQueryBuilder
from voyager_ogm.expressions import AggregationExpr, Expression
from voyager_ogm.relationships import (
    AsyncRelationshipManager,
    RelationshipDescriptor,
    RelationshipManager,
)

if TYPE_CHECKING:
    from voyager_ogm._voyager_rs import _SelectInLoadSpec


def takes_expression(expr: Expression) -> None: ...


class BadDefaults(Node):
    age: Mapped[int] = Field(default="x")  # expect-error
    tags: Mapped[list[str]] = Field(default_factory=dict)  # expect-error
    both: Mapped[int] = Field(default=0, default_factory=int)  # expect-error
    vector: Mapped[list[float]] = VectorProperty(dimensions=3, default="x")  # expect-error


class Person(Node):
    name: Mapped[str] = Field(primary_key=True)
    age: Mapped[int] = Field(default=0)


ok = Person(name="a", age=1)
bad_arg_type = Person(name="a", age="x")  # expect-error
bad_missing = Person()  # expect-error
bad_unknown = Person(name="a", unknown_kw=1)  # expect-error
bad_alias = Person("p")  # expect-error
wrong_read: str = ok.age  # expect-error
ok.age = "x"  # expect-error
class_wrong = Person.age > "x"  # expect-error
class_missing = Person.nonexistent  # expect-error

p = Person.alias("p")
assert p[Person.age] > "x"  # expect-error
p_age_wrong: str = p[Person.age]  # expect-error
bad_map_projection_target = p[Person.name].project("name")  # expect-error
q_ok: Query = Query.match(p).where(p[Person.age] > 1)
q_bad = Query.match(p).where(Person.age > "x")  # expect-error

class_field_metadata = Person.age.primary_key  # expect-error
bad_union = q_ok.union("not a query")  # expect-error
bad_union_all = q_ok.union_all(1)  # expect-error
bad_aggregation_function = AggregationExpr(p[Person.age], func="median")  # expect-error
bad_aggregation_function_positional = AggregationExpr(p[Person.age], "median")  # expect-error
takes_expression(STAR)  # expect-error
bad_label_operand = label("A") | "B"  # expect-error
bad_label_and = label("A") & "B"  # expect-error
bad_label_not = ~"A"  # expect-error
bad_label_name = label(1)  # expect-error

bad_call_expression = Query.call("db.labels", p[Person.name])  # expect-error
bad_call_aggregation = Query.call("db.labels", AggregationExpr("p", "age", "count"))  # expect-error
bad_call_name = Query.call(1)  # expect-error
bad_yield_item = Query.call("db.labels").yield_(1)  # expect-error
bad_call_map_key = Query.call("db.labels", {1: "x"})  # expect-error
bad_call_set = Query.call("db.labels", {1, 2})  # expect-error
bad_collect_subquery = Query.collect_subquery("not a query")  # expect-error
bad_fn_collect_subquery = fn.collect_subquery(1)  # expect-error
bad_call_subquery = Query.call_subquery("not a query")  # expect-error
bad_spec_pos = compile_query_from_spec({}, "f", None, True, "s", True, "x")  # expect-error
bad_imports = Query.call_subquery(Query().return_(v=1), import_vars=[1])  # expect-error
bad_batch = Query.call_subquery(Query(), batch_size="10")  # expect-error

session = Session(dialect="cypher")
bad_model_rows_type: list[dict[str, object]] = session.query(Person).all()  # expect-error
bad_model_first_type: Person = session.query(Person).first()  # expect-error
bad_return: list[Person] = session.query(Person).return_(Person.name).all()  # expect-error
bad_str_query_rows: list[Person] = session.query("p").all()  # expect-error
bad_none_query_rows: list[Person] = session.query(None).all()  # expect-error
bad_query_target_rows: list[Person] = session.query(q_ok).all()  # expect-error
bad_alias_proxy_rows: list[Person] = session.query(p).all()  # expect-error
bad_query_property_rows: list[dict[str, object]] = session.query(Person).query  # expect-error

nb_selectin = NativeQueryBuilder()
ok_spec: _SelectInLoadSpec = {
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
    "target_columns": [("id", "id")],
}
nb_selectin.selectin_relationship({"source_variable": "src"})  # expect-error
bad_dir: _SelectInLoadSpec = {**ok_spec, "direction": "sideways"}  # expect-error
bad_keys: _SelectInLoadSpec = {**ok_spec, "keys_param": 123}  # expect-error
bad_extra: _SelectInLoadSpec = {**ok_spec, "unknown_extra": True}  # expect-error
bad_node_labels_list: list[str] = ok.labels  # expect-error
bad_class_labels_list: list[str] = Person.class_labels  # expect-error


class SocialPersonNeg(Node):
    id: Mapped[str] = Field(primary_key=True)
    friends: RelationshipTo[SocialPersonNeg] = RelationshipTo(
        target="SocialPersonNeg", rel_type="SOCIAL_KNOWS"
    )


spn = SocialPersonNeg(id="spn1")
bad_cls_mgr: RelationshipManager[SocialPersonNeg] = SocialPersonNeg.friends  # expect-error
bad_cls_async: AsyncRelationshipManager[SocialPersonNeg] = SocialPersonNeg.friends  # expect-error
bad_inst_desc: RelationshipDescriptor[SocialPersonNeg] = spn.friends  # expect-error
bad_card = RelationshipTo(SocialPersonNeg, "K", cardinality="two")  # expect-error
if isinstance(spn.friends, RelationshipManager):
    bad_rel_first: SocialPersonNeg = spn.friends.first()  # expect-error
    bad_rel_one: SocialPersonNeg = spn.friends.one()  # expect-error
    bad_rel_edges: list[SocialPersonNeg] = spn.friends.with_edges()  # expect-error

bad_selectin_int = selectinload(123)  # expect-error
bad_selectin_field = selectinload(SocialPersonNeg.id)  # expect-error
bad_selectin_batch = selectinload(SocialPersonNeg.friends, batch_size="10")  # expect-error
bad_options_str = session.query(SocialPersonNeg).options("friends")  # expect-error
bad_options_desc = session.query(SocialPersonNeg).options(SocialPersonNeg.friends)  # expect-error
bad_chained_int = selectinload(SocialPersonNeg.friends).selectinload(123)  # expect-error
