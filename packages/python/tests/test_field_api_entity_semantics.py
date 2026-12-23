"""Regression tests for the #509 entity/query-alias boundary and renamed fields."""

from __future__ import annotations

import uuid

import pytest
from voyager_ogm import (
    Field,
    Mapped,
    Node,
    Query,
    Relationship,
)
from voyager_ogm.models import BoundField, PredicateExpr, reset_alias_counters


class Ticket(Node):
    id: Mapped[str] = Field(primary_key=True, default_factory=lambda: str(uuid.uuid4()))
    status: Mapped[str] = Field(default="open")


class Likes(Relationship):
    weight: Mapped[float] = Field(default=1.0)


class Person(Node):
    name: Mapped[str] = Field(primary_key=True)
    nickname: Mapped[str | None] = Field()


class Doc(Node):
    title: Mapped[str] = Field()
    views: Mapped[int] = Field(default=0)


class Movie(Node):
    title: Mapped[str] = Field(primary_key=True, name="movie_title")
    year: Mapped[int] = Field(default=2000, name="release_year")


class ActedIn(Relationship):
    role: Mapped[str] = Field(name="character_name")


class Animal(Node):
    name: Mapped[str] = Field()


class Dog(Animal):
    pass


class Cat(Animal):
    pass


@pytest.fixture(autouse=True)
def _reset_aliases() -> None:
    reset_alias_counters()


def test_zero_arg_construction_is_an_entity_with_defaults() -> None:
    ticket = Ticket()
    assert isinstance(ticket.id, str)
    assert ticket.status == "open"
    ticket.status = "closed"
    assert ticket.status == "closed"
    assert ticket.get("status") == "closed"
    assert Likes().weight == 1.0


def test_zero_arg_required_field_is_never_a_bound_field() -> None:
    person = Person()
    with pytest.raises(AttributeError, match="name"):
        _ = person.name
    assert not isinstance(getattr(person, "nickname", None), BoundField)


def test_unset_optional_field_reads_none_and_required_raises() -> None:
    person = Person(name="a")
    assert person.nickname is None
    assert person.get("nickname") is None
    assert (person.nickname or "none") == "none"

    unset = Person(name="a")
    unset._values.pop("name", None)
    with pytest.raises(AttributeError, match="name"):
        _ = unset.name


def test_set_entity_writes_only_explicitly_set_fields() -> None:
    a = Doc.alias("a")
    compiled = Query.match(a).where(a.title == "x").set(Doc(title="q")).compile("cypher")
    assert "a.views" not in compiled.statement
    assert "a.title = $__v1" in compiled.statement

    # An explicitly assigned default is written.
    compiled2 = Query.match(a).set(Doc(title="q", views=3)).compile("cypher")
    assert "a.views = $__v1" in compiled2.statement


def test_class_level_resolution_error_points_at_alias_entry_point() -> None:
    with pytest.raises(ValueError, match=r"Dog\.alias\('p'\)"):
        Query.match(Cat.alias("c")).where(Dog.name == "rex")


def test_legacy_none_positional_alias_still_auto_aliases() -> None:
    with pytest.warns(DeprecationWarning, match="is deprecated for query aliasing"):
        person = Person(None)
    assert person.alias.startswith("_person_")
    statement = Query.match(person).where(person.name == "a").compile("cypher").statement
    assert statement == f"MATCH ({person.alias}:Person {{name: $__v0}})"


def test_inherited_class_fields_bind_to_the_accessed_owner() -> None:
    assert Dog.name.model_class is Dog
    assert Cat.name.model_class is Cat
    assert Animal.name.model_class is Animal

    dog = Dog.alias("d")
    statement = Query.match(dog).where(Dog.name == "rex").return_(dog).compile("cypher").statement
    assert statement == "MATCH (d:Dog {name: $__v0}) RETURN d"

    animal = Animal.alias("a")
    statement2 = (
        Query.match(animal).where(Animal.name == "x").return_(animal).compile("cypher").statement
    )
    assert statement2 == "MATCH (a:Animal {name: $__v0}) RETURN a"


def test_alias_proxy_uses_database_property_name_for_renamed_fields() -> None:
    movie = Movie.alias("m")
    assert movie.year.field_name == "release_year"
    statement = Query.match(movie).where(movie.year > 1990).compile("cypher").statement
    assert statement == "MATCH (m:Movie) WHERE m.release_year > $__v0"
    assert movie[Movie.year].field_name == "release_year"


def test_entity_reads_and_writes_use_attribute_name_for_renamed_fields() -> None:
    movie = Movie(title="T")
    assert movie.title == "T"
    assert movie.year == 2000
    assert movie._values == {"title": "T", "year": 2000}
    movie.year = 1999
    assert movie.year == 1999
    assert movie.get("release_year") == 1999

    acted = ActedIn(role="Neo")
    assert acted.role == "Neo"
    assert acted._values == {"role": "Neo"}


def test_renamed_field_default_factory_does_not_leave_a_stray_key() -> None:
    class Tagged(Node):
        id: Mapped[str] = Field(primary_key=True)
        tags: Mapped[list[str]] = Field(default_factory=list, name="tag_list")

    tagged = Tagged(id="1")
    tagged.tags.append("x")
    assert tagged._values == {"id": "1", "tags": ["x"]}
    compiled = Query.create(tagged).compile("cypher")
    assert "tag_list" in compiled.statement
    assert " tags:" not in compiled.statement
    assert "tag_list" not in tagged._values


def test_proxy_rejects_a_field_from_another_model() -> None:
    class Other(Node):
        value: Mapped[int] = Field(default=0)

    person = Person.alias("p")
    with pytest.raises(ValueError, match="different model"):
        _ = person[Other.value]


def test_bound_field_identity_equality_keeps_set_and_dict_protocols() -> None:
    first = BoundField("p", "name")
    same = BoundField("p", "name")
    other = BoundField("p", "age")
    assert first == same
    assert first in {same}
    assert {first: "name"}[same] == "name"
    assert isinstance(first == other, PredicateExpr)


def test_model_alias_without_argument_generates_a_unique_alias() -> None:
    first = Person.alias()
    second = Person.alias()
    assert first.alias != second.alias
    assert isinstance(Query.match(first).where(first.name == "a").return_(first), Query)
