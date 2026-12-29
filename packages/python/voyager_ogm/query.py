"""Voyager OGM Fluent Query Builder.

Provides an intuitive, fluent query interface that generates multi-dialect
graph queries (openCypher, SQL:2023 PGQ, ISO GQL) backed by a native Rust AST engine.
"""

from __future__ import annotations

import datetime
import functools
import threading
import weakref
from collections.abc import Callable, Mapping, Sequence
from collections.abc import Set as AbstractSet
from dataclasses import dataclass
from dataclasses import field as dc_field
from typing import TYPE_CHECKING, Any, Concatenate, Generic, ParamSpec, TypeVar, Union, cast

from voyager_ogm._voyager_rs import NativeQueryBuilder, VoyagerError
from voyager_ogm.expressions import (
    AggregationFunction,
    AliasedExpr,
    BinaryExpr,
    Expression,
    FunctionExpr,
    LabelExpr,
    LiteralExpr,
    ParamExpr,
    PropExpr,
    SubqueryExpr,
    UnaryExpr,
    WildcardExpr,
    _ExpressionBase,
    _reject_aggregation,
    _reject_wildcard,
    to_expression,
)
from voyager_ogm.models import (
    AggregationExpr,
    AliasProxy,
    BoundField,
    FieldConstraintError,
    Mapped,
    Node,
    PredicateExpr,
    Relationship,
    SchemaValidationError,
    _get_next_alias,
    _native_merge_key_fields,
)

if TYPE_CHECKING:
    from decimal import Decimal
    from uuid import UUID

    from voyager_ogm.types import Duration, Point

_P = ParamSpec("_P")
_R = TypeVar("_R")
_Self = TypeVar("_Self")

# One positional or keyword argument of ``Query.call``. A procedure argument is
# bound as a parameter, so it must be a value the driver can bind, not an
# expression object: build the value in Python. ``Query.call`` accepts exactly
# the Python values of the literal converter: ``bool``, ``int``, ``float``,
# ``str``, ``None``, a ``list``/``tuple``/``dict`` of those, ``date``,
# ``datetime``, ``time``, ``timedelta``, ``Decimal``, ``UUID``, ``Duration`` and
# ``Point``. The containers are typed with the covariant ``Sequence`` and
# ``Mapping`` so a ``list[int]``, ``tuple[str, ...]`` or ``dict[str, int]``
# variable is accepted; ``Query.call`` converts a sequence to a ``list`` and a
# mapping to a ``dict`` before the native call, while a ``str`` stays a scalar.
# A named parameter has to come from Query Spec (``["param", name]``) because
# ``param()`` is an expression, not a literal value.
_ProcedureArg = Union[
    int,
    float,
    str,
    bool,
    None,
    Sequence[object],
    Mapping[str, object],
    datetime.date,
    datetime.datetime,
    datetime.time,
    datetime.timedelta,
    "Decimal",
    "UUID",
    "Duration",
    "Point",
]


def _procedure_argument(value: object) -> object:
    """Converts a covariant procedure argument to the container the native layer binds."""
    if isinstance(value, str):
        return value
    if isinstance(value, (list, tuple)):
        return [_procedure_argument(item) for item in value]
    if isinstance(value, Mapping):
        return {key: _procedure_argument(item) for key, item in value.items()}
    return value


def _supported_set_forms_message(clause: str = "set") -> str:
    return (
        f"Supported forms: {clause}(p.city == value), "
        f"a Node with changed fields, "
        f'{clause}(**{{"p.city": value}})'
    )


def _raise_label_expr_conflict(detail: str) -> None:
    """Rejects a label expression combined with a model class or alias."""
    raise VoyagerError(
        f"a label expression cannot be combined with {detail}: "
        "pass the model alone, or use a variable name with label(...)",
        code="INVALID_CLAUSE",
    )


def _relationship_conflict_detail(rel: object) -> str:
    """Names what already fills the relationship position in a conflicting call."""
    if isinstance(rel, (str, list)):
        return "a relationship type or model class/alias"
    return "a Relationship model class or alias"


class hybridmethod(Generic[_Self, _P, _R]):  # noqa: N801
    """Descriptor enabling a method to be called either on a class or on an instance.

    When called on a class (e.g. ``Query.match(...)``), it passes the class as the first argument.
    When called on an instance (e.g. ``q.match(...)``), it passes the instance as the first argument.

    The first parameter is a type variable rather than ``Any`` so a decorated
    method keeps its real signature for type checkers: ``Query.call`` is checked
    as ``(procedure_name: str, *args, **kwargs) -> Query``.
    """

    def __init__(self, func: Callable[Concatenate[_Self, _P], _R]) -> None:
        self.func = func
        self.__doc__ = func.__doc__
        self.__name__ = getattr(func, "__name__", "hybridmethod")

    def __get__(self, instance: Query | None, owner: type[Query] | None = None) -> Callable[_P, _R]:
        func = cast(Callable[..., _R], self.func)
        if instance is None:
            return cast(Callable[_P, _R], functools.partial(func, owner))
        return cast(Callable[_P, _R], functools.partial(func, instance))


@dataclass(frozen=True)
class ColumnMeta:
    """Metadata describing an output projection column in a compiled query.

    Attributes:
        name: Canonical output column name (or alias).
        alias: Explicit column alias if declared with `AS <alias>`.
    """

    name: str
    alias: str | None = None


# Dialects whose compiled text psycopg can execute, mapped to the driver
# layer used for placeholder rewriting and parameter encoding.
_PSYCOPG_DIALECT_ENGINES = {
    "age": "age",
    "apache_age": "age",
    "postgres_age": "age",
    "sql_pgq": "postgres",
    "pgq": "postgres",
    "sql": "postgres",
}


@dataclass(frozen=True)
class CompiledQuery:
    """Compiled parameterized graph query statement and parameters.

    Attributes:
        statement: The parameterized query string formatted for the target dialect.
            Apache AGE text carries one outer ``%s`` for the agtype parameter map
            when parameters are bound and leaves a literal ``%`` (modulo and
            similar) as a single ``%``; Voyager sessions execute it as is. When
            parameters are bound, :meth:`for_psycopg` doubles that ``%`` for
            psycopg; with no parameters it returns the text unchanged and
            ``None`` for the parameters. SQL/PGQ text keeps ``$name``
            placeholders, which :meth:`for_psycopg` rewrites for psycopg. A
            driver with no ``%`` interpolation (``psql``, the extended protocol)
            must replace the AGE ``%s`` with its own placeholder (and supply the
            agtype JSON map) or use the SQL/PGQ ``$name`` placeholders directly;
            a single ``%`` stays as it is.
        parameters: Deterministic dictionary mapping parameter names (e.g. '__v0') to values.
        execution_mode: Query execution mode ('normal', 'explain', 'profile', 'explain_and_profile').
        columns: List of projected column metadata items.
        contains_mutation: Whether the compiled AST has a mutating clause, or ``None``
            when the value was hand-built or its serialized field is absent. Protected
            and read-only execution always runs parameter-aware lexical classification
            over the merged parameters; an explicit ``True`` escalates the verdict,
            ``False`` never weakens lexical classification, and ``None`` leaves the
            verdict to lexical classification and session policy (using raw-statement
            policy rules when ``contains_destructive_mutation`` is ``None``).
        contains_destructive_mutation: Whether the compiled AST has a destructive clause,
            or ``None`` when unknown. When ``None``, protected execution applies raw
            statement policy rules instead of compiled-only rules.
        mutation_clause: Canonical keyword of the first mutating clause, if known.
        destructive_clause: Canonical keyword of the first destructive clause, if known.
    """

    statement: str
    parameters: dict[str, Any]
    execution_mode: str = "normal"
    columns: list[ColumnMeta] = dc_field(default_factory=list)
    contains_mutation: bool | None = None
    contains_destructive_mutation: bool | None = None
    mutation_clause: str | None = None
    destructive_clause: str | None = None
    dialect: str | None = None
    _hidden_columns: tuple[str, ...] = dc_field(default=(), repr=False, compare=False)

    def for_psycopg(
        self,
        parameters: Mapping[str, object] | None = None,
        *,
        standard_conforming_strings: bool = True,
    ) -> tuple[str, tuple[str] | list[object] | None]:
        """Returns this query's ``(statement, parameters)`` for a psycopg cursor.

        ``cursor.execute(*compiled.for_psycopg({"min": 15}))`` sends the same
        text and parameters :class:`~voyager_ogm.bridge.PostgresBridge` sends
        for the statement with the same values. Caller values in ``parameters``
        are merged over ``self.parameters`` exactly as
        ``Session.execute(compiled, parameters)`` merges them: runtime parameter
        keys using the reserved ``__v`` prefix (ASCII case-insensitive) raise
        ``VoyagerInputValueError`` with code ``INVALID_INPUT``, and a runtime value
        wins on a name collision with a ``RUNTIME_PARAM_KEY_COLLISION`` warning
        naming the key.

        When the merged parameter map is non-empty, a literal ``%`` is doubled,
        SQL/PGQ ``$name`` placeholders become ``%s``, and an Apache AGE
        parameter map is sent as one JSON value. With no parameters the text is
        returned unchanged and the parameters are ``None``, which psycopg
        executes without interpreting ``%``. Only Apache AGE (``age``,
        ``apache_age``, ``postgres_age``) and PostgreSQL SQL/PGQ (``sql_pgq``,
        ``pgq``, ``sql``) compiled queries are supported; a hand-built
        ``CompiledQuery`` must set ``dialect`` to one of those names.

        The statement must be compiler output: do not pre-double ``%`` by hand,
        because hand-built text is formatted the way the bridge would format it.
        ``standard_conforming_strings`` must match the connection that executes
        the text; it defaults to the PostgreSQL setting ``on``. Only a
        dollar-quoted (``$$...$$`` or ``$tag$...$tag$``) Apache AGE ``cypher(...)``
        body is validated; a hand-built statement whose body is a single-quoted
        string is not checked.

        Raises:
            VoyagerInputValueError: Subclass of ``VoyagerError`` with code
                ``INVALID_INPUT`` when any runtime parameter key in ``parameters``
                uses the compiler-reserved ``__v`` prefix.
            VoyagerError: With code ``UNSUPPORTED_DIALECT`` when ``dialect`` is
                missing or is not a PostgreSQL dialect this helper can format.
            VoyagerError: With code ``INVALID_INPUT`` when a ``$name``
                referenced by the statement has no value in the merged map
                (including a ``param()`` inside an Apache AGE ``cypher(...)``
                body), when it uses a positional ``$1`` placeholder (SQL/PGQ),
                or when a placeholder name is invalid (for example a digit-first
                name in an Apache AGE body).
            VoyagerError: With code ``UNTERMINATED_QUERY_TEXT`` when the
                statement ends inside a string, quoted identifier, comment, or
                dollar-quoted string.
            ValueError: When a merged value bound to ``SKIP``, ``OFFSET``, or
                ``LIMIT`` is not a non-negative integer.
        """
        dialect = self.dialect.strip().lower() if isinstance(self.dialect, str) else None
        if dialect not in _PSYCOPG_DIALECT_ENGINES:
            missing_dialect = not isinstance(self.dialect, str) or not self.dialect.strip()
            raise VoyagerError(
                "for_psycopg() supports only the 'age' and 'sql_pgq' dialects; "
                f"this query was compiled for {self.dialect!r}",
                code="UNSUPPORTED_DIALECT",
                context={
                    "dialect": self.dialect,
                    "reason": "unknown_dialect" if missing_dialect else "unsupported_feature",
                },
            )
        engine = _PSYCOPG_DIALECT_ENGINES[dialect]
        from voyager_ogm._voyager_rs import ensure_age_parameters_bound
        from voyager_ogm.bridges.postgres import format_pg_statement_for_psycopg
        from voyager_ogm.session import _merge_runtime_parameters

        merged = _merge_runtime_parameters(self.parameters or {}, parameters)
        if engine == "age" and "$" in self.statement:
            ensure_age_parameters_bound(
                self.statement,
                merged,
                standard_conforming_strings=standard_conforming_strings,
                engine=engine,
            )
        _, statement, formatted = format_pg_statement_for_psycopg(
            self.statement,
            merged,
            dialect=dialect,
            engine=engine,
            standard_conforming_strings=standard_conforming_strings,
        )
        return statement, formatted


@dataclass(frozen=True)
class ConformanceDiagnostic:
    """A diagnostic finding from validating query topology against a schema registry."""

    severity: str
    code: str
    message: str
    entity_id: str | None = None
    suggestion: str | None = None


@dataclass(frozen=True)
class ConformanceReport:
    """Aggregated schema conformance report for a graph query."""

    is_valid: bool
    diagnostics: list[ConformanceDiagnostic] = dc_field(default_factory=list)
    errors: list[str] = dc_field(default_factory=list)
    warnings: list[str] = dc_field(default_factory=list)

    def raise_if_invalid(self) -> None:
        """Raises SchemaValidationError if the report contains error diagnostics."""
        if not self.is_valid:
            lines = [
                f"- [{d.code}] {d.message}" + (f" ({d.suggestion})" if d.suggestion else "")
                for d in self.diagnostics
                if d.severity == "ERROR"
            ]
            raise SchemaValidationError("Query topology violates schema:\n" + "\n".join(lines))


def _resolve_fulltext_target(
    index_or_model: str | Any,
    dialect: str = "cypher",
) -> tuple[bool, str, str, list[str]]:
    """Resolves full-text search target into (is_relationship, target_name, falkordb_target, properties).

    FalkorDB executes full-text procedures against node labels or relationship type names directly
    (e.g. ``CALL db.idx.fulltext.queryNodes('Label', ...)``), whereas openCypher / Neo4j
    and Memgraph reference the index by its created identifier name.

    Note:
        When using FalkorDB with custom index names that differ from canonical conventions,
        pass the model class (Node or Relationship) rather than a raw index name string,
        so that the label or relationship type can be reliably resolved.

    Returns:
        tuple[bool, str, str, list[str]]: (is_rel, target_name, falkordb_target, properties)
    """
    from voyager_ogm.schema import (
        SchemaRegistry,
        _is_relationship_model,
        canonical_fulltext_index_name,
    )

    if isinstance(index_or_model, str):
        reg = SchemaRegistry.global_registry()
        if reg.has_relationship(index_or_model):
            rel_schema = reg.get_relationship(index_or_model)
            rel_type = (
                rel_schema.get("type_name", index_or_model.upper())
                if rel_schema
                else index_or_model.upper()
            )
            ft_list = rel_schema.get("fulltext_indexes", []) if rel_schema else []
            props = [str(p) for p in ft_list[0].get("properties", [])] if ft_list else []
            if ft_list and ft_list[0].get("name"):
                target_name = ft_list[0]["name"]
            elif ft_list:
                target_name = canonical_fulltext_index_name(rel_type, props, dialect=dialect)
            else:
                target_name = canonical_fulltext_index_name(rel_type, [], dialect=dialect)
            return True, target_name, rel_type, props
        elif reg.has_node(index_or_model):
            node_schema = reg.get_node(index_or_model)
            primary_lbl = (
                node_schema.get("labels", [index_or_model])[0] if node_schema else index_or_model
            )
            ft_list = node_schema.get("fulltext_indexes", []) if node_schema else []
            props = [str(p) for p in ft_list[0].get("properties", [])] if ft_list else []
            if ft_list and ft_list[0].get("name"):
                target_name = ft_list[0]["name"]
            elif ft_list:
                target_name = canonical_fulltext_index_name(primary_lbl, props, dialect=dialect)
            else:
                target_name = canonical_fulltext_index_name(primary_lbl, [], dialect=dialect)
            return False, target_name, primary_lbl, props
        else:
            # Custom string index name without registered schema.
            # Avoid lossy string splitting (e.g. index_search -> search).
            return False, index_or_model, index_or_model, []

    # Model class path (Node or Relationship)
    is_rel = _is_relationship_model(index_or_model)
    if is_rel:
        entity_tag = (
            getattr(index_or_model, "__type__", None)
            or getattr(index_or_model, "__name__", "REL").upper()
        )
    else:
        entity_tag = getattr(
            index_or_model,
            "_cached_label",
            getattr(index_or_model, "__name__", "Node"),
        )

    ft_list = getattr(index_or_model, "__fulltext_indexes__", None)
    model_props: list[str] = []
    if ft_list:
        ft0 = ft_list[0]
        props_raw = getattr(ft0, "properties", None) or (
            ft0.get("properties") if isinstance(ft0, dict) else []
        )
        model_props = (
            [str(p) for p in props_raw]
            if isinstance(props_raw, (list, tuple))
            else ([str(props_raw)] if props_raw else [])
        )
        ft_name = getattr(ft0, "name", None) or (ft0.get("name") if isinstance(ft0, dict) else None)
        if ft_name:
            target_name = ft_name
        else:
            target_name = canonical_fulltext_index_name(entity_tag, model_props, dialect=dialect)
    else:
        target_name = canonical_fulltext_index_name(entity_tag, [], dialect=dialect)

    return is_rel, target_name, entity_tag, model_props


class Query:
    """Fluent Graph Query Builder with multi-dialect compilation.

    Constructs graph query ASTs with chainable pattern matching, relationship
    traversals, filter predicates, aggregations, and pagination.

    Example:
        >>> p = Person.alias("p")
        >>> query = (
        ...     Query.match(p)
        ...     .where(p.age >= 21)
        ...     .return_(p.name, p.age)
        ...     .limit(10)
        ... )
        >>> compiled = query.compile("cypher")
    """

    def __init__(self) -> None:
        """Initializes a new query builder with an underlying Rust AST arena."""
        self._native = NativeQueryBuilder()
        self._optimize: bool | None = None
        self._optimization_level: str | None = None

    def has_mutations(self) -> bool:
        """Returns True if this query contains any mutating clauses (CREATE, MERGE, SET, DELETE, REMOVE)."""
        has_mut = getattr(self._native, "has_mutations", None)
        if callable(has_mut):
            return bool(has_mut())
        return False

    def contains_mutation(self) -> bool:
        """Returns True if the query AST contains any mutation clause."""
        return self.has_mutations()

    def has_destructive_mutations(self) -> bool:
        """Returns True if this query contains any destructive clauses (DELETE, DETACH DELETE, REMOVE)."""
        has_dest = getattr(self._native, "has_destructive_mutations", None)
        if callable(has_dest):
            return bool(has_dest())
        return False

    def contains_destructive_mutation(self) -> bool:
        """Returns True if the query AST contains any destructive mutation clause."""
        return self.has_destructive_mutations()

    def _first_mutation_clause(self) -> str | None:
        fn = getattr(self._native, "first_mutation_clause", None)
        if callable(fn):
            val = fn()
            return str(val) if val is not None else None
        return None

    def _first_destructive_clause(self) -> str | None:
        fn = getattr(self._native, "first_destructive_clause", None)
        if callable(fn):
            val = fn()
            return str(val) if val is not None else None
        return None

    def explain(self) -> Query:
        """Sets execution mode to explain (dry run plan explanation without query execution).

        Returns:
            The Query instance chained with explain mode.
        """
        self._native.explain()
        return self

    def profile(self) -> Query:
        """Sets execution mode to profile (plan explanation with live runtime profiling metrics).

        Returns:
            The Query instance chained with profile mode.
        """
        self._native.profile()
        return self

    @property
    def execution_mode(self) -> str:
        """Returns the current execution mode of this query ('normal', 'explain', 'profile', 'explain_and_profile')."""
        return self._native.execution_mode()

    def clone(self) -> Query:
        """Returns an independent clone of this query with its own AST arena."""
        q = Query.__new__(self.__class__)
        q._native = self._native.clone_builder()
        q._optimize = self._optimize
        q._optimization_level = self._optimization_level
        hidden = _get_query_hidden_columns(self)
        if hidden:
            _set_query_hidden_columns(q, hidden)
        return q

    def __copy__(self) -> Query:
        return self.clone()

    def __deepcopy__(self, memo: Any) -> Query:
        return self.clone()

    @staticmethod
    def _db_property_names(entity: Node | Relationship) -> dict[str, str]:
        """Maps entity attribute names to database property names."""
        schema = getattr(type(entity), "_schema_fields", {})
        return {attr: (getattr(field, "name", None) or attr) for attr, field in schema.items()}

    @staticmethod
    def _extract_instance_properties(
        entity: Node | Relationship, *, include_explicit_none: bool = False
    ) -> list[tuple[str, Any]]:
        """Extracts property values explicitly set on an entity instance.

        Explicitly supplied ``None`` values are omitted unless
        ``include_explicit_none`` is set. They are then included so a MERGE can
        clear a stored property, while values filled from a declared default stay
        omitted unless the caller supplied them.
        """
        values: dict[str, Any] = getattr(entity, "_values", {})
        dirty: dict[str, Any] = getattr(entity, "_dirty_fields", {})
        names = Query._db_property_names(entity)
        combined: dict[str, Any] = dict(values)
        combined.update(dirty)
        if not include_explicit_none:
            return [(names.get(k, k), v) for k, v in combined.items() if v is not None]
        defaulted = set(getattr(entity, "_defaulted_fields", set()))
        return [
            (names.get(k, k), v) for k, v in combined.items() if v is not None or k not in defaulted
        ]

    @staticmethod
    def _extract_merge_properties(
        entity: Node,
    ) -> tuple[list[tuple[str, Any]], list[tuple[str, Any]], list[tuple[str, Any]]]:
        """Splits instance properties into MERGE key, match, and create-only values.

        The native schema registry decides which supplied properties form the
        key: the primary key when supplied, otherwise supplied unique fields,
        otherwise every supplied property. Default-filled values are create-only
        and therefore never participate in the key or the match payload. This
        helper only partitions the values along that native decision.
        """
        all_props = Query._extract_instance_properties(entity, include_explicit_none=True)
        names = Query._db_property_names(entity)
        defaulted = {names.get(k, k) for k in getattr(entity, "_defaulted_fields", set())}
        supplied = [name for name, _ in all_props]
        key_names = set(_native_merge_key_fields(type(entity), supplied, defaulted))

        key_props = [(k, v) for k, v in all_props if k in key_names]
        other_props = [(k, v) for k, v in all_props if k not in key_names and k not in defaulted]
        default_props = [(k, v) for k, v in all_props if k in defaulted]
        return key_props, other_props, default_props

    def _resolve_model_alias(self, model_class: type | None) -> str:
        """Resolves a model class reference to the query variable alias generated for it."""
        if model_class is None:
            raise ValueError(
                "Cannot resolve class-level field: owning model class is unknown. "
                "Use a query alias instead (e.g. p = Person.alias('p'))."
            )
        candidate_labels: list[str] = []
        if isinstance(model_class, type) and issubclass(model_class, Node):
            cached = getattr(model_class, "_cached_labels", None)
            if cached:
                candidate_labels.extend(cached)
            raw = getattr(model_class, "__labels__", None)
            if raw:
                candidate_labels.extend(raw)
        elif isinstance(model_class, type) and issubclass(model_class, Relationship):
            cached_types = getattr(model_class, "_cached_types", None)
            if cached_types:
                candidate_labels.extend(cached_types)
            cached_type = getattr(model_class, "_cached_type", None)
            if cached_type:
                candidate_labels.append(cached_type)
            raw_t = getattr(model_class, "__type__", None)
            if raw_t:
                candidate_labels.append(raw_t)
        name = getattr(model_class, "__name__", str(model_class))
        candidate_labels.append(name)
        dedup_labels = list(dict.fromkeys(candidate_labels))
        matches = self._native.find_variables_by_labels(dedup_labels)
        if len(matches) == 1:
            return matches[0]
        elif len(matches) == 0:
            raise ValueError(
                f"Class-level field on '{name}' cannot be resolved: "
                f"no pattern for '{name}' exists in the query. "
                f"Use an aliased instance instead (e.g. p = {name}.alias('p'))."
            )
        else:
            raise ValueError(
                f"Class-level field on '{name}' is ambiguous: "
                f"multiple patterns ({', '.join(matches)}) were created from '{name}'. "
                f"Use an aliased instance instead (e.g. p = {name}.alias('p'))."
            )

    def _resolve_expr(self, expr: Any) -> Any:
        """Recursively resolves class-level fields and expressions to bound aliases."""
        if isinstance(expr, Mapped):
            owner = getattr(expr, "_owner", None)
            alias = self._resolve_model_alias(owner)
            return BoundField(alias, expr.name or "", model_class=owner)

        if isinstance(expr, BoundField):
            if (not expr.target_alias) and expr.model_class is not None:
                alias = self._resolve_model_alias(expr.model_class)
                return BoundField(alias, expr.field_name, model_class=expr.model_class)
            return expr

        if isinstance(expr, PropExpr):
            if (not expr.target_alias) and expr.model_class is not None:
                alias = self._resolve_model_alias(expr.model_class)
                return PropExpr(alias, expr.field_name, model_class=expr.model_class)
            return expr

        if isinstance(expr, PredicateExpr):
            target = expr.target
            if (not target) and expr.model_class is not None:
                target = self._resolve_model_alias(expr.model_class)
            resolved_val = self._resolve_expr(expr.value)
            return PredicateExpr(
                target,
                expr.field,
                expr.op,
                resolved_val,
                model_class=expr.model_class,
            )

        if isinstance(expr, AggregationExpr):
            if expr.expr is not None:
                return AggregationExpr(
                    self._resolve_expr(expr.expr),
                    func=expr.func,
                    model_class=expr.model_class,
                )
            target = expr.target
            if (not target) and expr.model_class is not None:
                target = self._resolve_model_alias(expr.model_class)
            return AggregationExpr(
                target,
                expr.field,
                expr.func,
                model_class=expr.model_class,
            )

        if isinstance(expr, BinaryExpr):
            left = self._resolve_expr(expr.left)
            right = self._resolve_expr(expr.right)
            return BinaryExpr(left, expr.op, right)

        if isinstance(expr, UnaryExpr):
            operand = self._resolve_expr(expr.operand)
            return UnaryExpr(expr.op, operand)

        if isinstance(expr, FunctionExpr):
            args = [self._resolve_expr(a) for a in expr.args]
            return FunctionExpr(expr.name, args)

        if isinstance(expr, AliasedExpr):
            inner = self._resolve_expr(expr.expr)
            return AliasedExpr(inner, expr.alias)

        if isinstance(expr, (list, tuple)):
            resolved_list = [self._resolve_expr(x) for x in expr]
            return type(expr)(resolved_list)

        return expr

    @staticmethod
    def exists(subquery_or_pattern: Any) -> Any:
        """Creates an existential subquery expression `EXISTS { MATCH ... }`."""
        if hasattr(subquery_or_pattern, "has_mutations") and subquery_or_pattern.has_mutations():
            raise ValueError("Subqueries do not support mutating clauses (CREATE/MERGE/SET/DELETE)")
        elif (
            hasattr(subquery_or_pattern, "_native")
            and hasattr(subquery_or_pattern._native, "has_mutations")
            and subquery_or_pattern._native.has_mutations()
        ):
            raise ValueError("Subqueries do not support mutating clauses (CREATE/MERGE/SET/DELETE)")
        from voyager_ogm.fn import exists as fn_exists

        return fn_exists(subquery_or_pattern)

    @staticmethod
    def count(subquery_or_expr: Any) -> Any:
        """Creates a scalar subquery `COUNT { MATCH ... }` or function `count(expr)`."""
        if hasattr(subquery_or_expr, "has_mutations") and subquery_or_expr.has_mutations():
            raise ValueError("Subqueries do not support mutating clauses (CREATE/MERGE/SET/DELETE)")
        elif (
            hasattr(subquery_or_expr, "_native")
            and hasattr(subquery_or_expr._native, "has_mutations")
            and subquery_or_expr._native.has_mutations()
        ):
            raise ValueError("Subqueries do not support mutating clauses (CREATE/MERGE/SET/DELETE)")
        from voyager_ogm.fn import count as fn_count

        return fn_count(subquery_or_expr)

    @staticmethod
    def collect_subquery(subquery: Query) -> SubqueryExpr:
        """Creates a scalar list-collecting subquery `COLLECT { MATCH ... RETURN ... }`.

        The subquery must return exactly one column and may not contain a write
        clause. It sees the outer query's variables, so it can correlate on a
        bound name.
        """
        from voyager_ogm.fn import collect_subquery as fn_collect_subquery

        return fn_collect_subquery(subquery)

    def _start_match_clause(self, optional: bool = False) -> None:
        if optional:
            self._native.optional_match()
        else:
            self._native.match()

    def _start_create_clause(self) -> None:
        self._native.create()

    def _start_merge_clause(self) -> None:
        self._native.merge()

    @hybridmethod
    def match(
        self: Any,
        node_or_type: Node | AliasProxy[Any] | type[Any] | str | None = None,
        labels: list[str] | str | LabelExpr | None = None,
        variable: str | None = None,
    ) -> Query:
        """Starts or appends a standard MATCH clause.

        Args:
            node_or_type: Optional Node instance, subclass, or variable alias.
            labels: Optional label expression, label, or list of labels.
            variable: Optional variable alias name.

        Returns:
            The Query instance initialized or chained with the MATCH clause.
        """
        if isinstance(self, type):
            q = self()
        else:
            q = self
        q._start_match_clause(optional=False)
        if node_or_type is not None or labels is not None or variable is not None:
            q.node(node_or_type, labels=labels, variable=variable)
        return q

    @hybridmethod
    def match_node(
        self: Any,
        variable: str | None = None,
        labels: list[str] | str | LabelExpr | None = None,
    ) -> Query:
        """Convenience method that begins or appends a MATCH clause for a single node."""
        return self.match(variable=variable, labels=labels)

    @hybridmethod
    def match_patterns(self: Any, *patterns: Any) -> Query:
        """Combines multiple independent path patterns into a single MATCH clause.

        Args:
            *patterns: Query or Path instances representing independent path chains.

        Returns:
            The Query instance with the combined MATCH patterns.
        """
        if isinstance(self, type):
            q = self()
        else:
            q = self

        q._native.match()
        seen_vars: set[str] = set()
        first_pattern = True

        for pat in patterns:
            if isinstance(pat, Query):
                if pat.has_mutations():
                    raise ValueError("Cannot import mutating query into MATCH clause")
                first_pattern = False
                seen_vars = set(q._native.import_match_patterns(pat._native, list(seen_vars)))
            elif isinstance(pat, (Node, AliasProxy)):
                if not first_pattern:
                    q.pattern()
                first_pattern = False
                if pat.alias and pat.alias in seen_vars:
                    q.node(pat.alias)
                else:
                    if pat.alias:
                        seen_vars.add(pat.alias)
                    q.node(pat)
        return q

    @hybridmethod
    def create(
        self: Any,
        node_or_type: Node | AliasProxy[Any] | type[Any] | str | None = None,
        labels: list[str] | str | LabelExpr | None = None,
        variable: str | None = None,
    ) -> Query:
        """Starts or appends a CREATE mutation clause.

        Args:
            node_or_type: Optional Node instance, subclass, or variable alias.
            labels: Optional label expression, label, or list of labels.
            variable: Optional variable alias name.

        Returns:
            The Query instance initialized or chained with the CREATE clause.
        """
        if isinstance(self, type):
            q = self()
        else:
            q = self
        q._start_create_clause()
        if node_or_type is not None or labels is not None or variable is not None:
            q.node(node_or_type, labels=labels, variable=variable)
        return q

    @hybridmethod
    def merge(
        self: Any,
        node_or_type: Node | AliasProxy[Any] | type[Any] | str | None = None,
        labels: list[str] | str | LabelExpr | None = None,
        variable: str | None = None,
    ) -> Query:
        """Starts or appends a MERGE idempotent upsert clause.

        Args:
            node_or_type: Optional Node instance, subclass, or variable alias.
            labels: Optional label expression, label, or list of labels.
            variable: Optional variable alias name.

        Returns:
            The Query instance initialized or chained with the MERGE clause.
        """
        if isinstance(self, type):
            q = self()
        else:
            q = self
        q._start_merge_clause()
        if node_or_type is not None or labels is not None or variable is not None:
            q.node(node_or_type, labels=labels, variable=variable)
        return q

    @staticmethod
    def _relationship_endpoint_alias(endpoint: Node | AliasProxy[Any] | str, role: str) -> str:
        """Resolves a relationship endpoint to the alias bound earlier in the query."""
        if isinstance(endpoint, (Node, AliasProxy)):
            return endpoint.alias
        if isinstance(endpoint, str) and endpoint:
            return endpoint
        raise TypeError(
            f"create_relationship {role} must be a Node, AliasProxy, or alias string, "
            f"got {type(endpoint).__name__}"
        )

    @staticmethod
    def _relationship_variable(
        rel: Relationship | AliasProxy[Any] | type[Relationship] | str,
        variable: str | None,
    ) -> str | None:
        """Returns the requested relation alias, falling back to an explicitly supplied instance alias."""
        if variable is not None:
            return variable
        if isinstance(rel, (Relationship, AliasProxy)) and rel._alias_is_explicit:
            return rel.alias
        return None

    @staticmethod
    def _relationship_set_variable(
        rel: Relationship | AliasProxy[Any] | type[Relationship] | str,
        rel_type: str,
        variable: str | None,
    ) -> str:
        """Returns the alias targeting ON CREATE SET / ON MATCH SET assignments.

        An explicit alias always wins. Otherwise a Relationship instance contributes
        its own alias (the MERGE pattern and the SET clauses must name the same
        variable), and a Relationship subclass or type string gets a fresh alias
        generated with the same helper used for node and relationship aliases.
        """
        if variable is not None:
            return variable
        if isinstance(rel, (Relationship, AliasProxy)):
            return rel.alias
        return _get_next_alias(rel_type)

    @staticmethod
    def _relationship_creation_parts(
        rel: Relationship | AliasProxy[Any] | type[Relationship] | str,
    ) -> tuple[str, str, list[tuple[str, Any]], AbstractSet[str]]:
        """Extracts type, direction, properties, and defaulted property names from a relationship."""
        if isinstance(rel, Relationship):
            return (
                rel.edge_type,
                getattr(type(rel), "__direction__", "outgoing"),
                Query._extract_instance_properties(rel),
                set(getattr(rel, "_defaulted_fields", set())),
            )
        if isinstance(rel, AliasProxy):
            model_cls = rel._model_cls
            return (
                rel.edge_type,
                getattr(model_cls, "__direction__", "outgoing"),
                [],
                set(),
            )
        if isinstance(rel, type) and issubclass(rel, Relationship):
            rel_type = (
                getattr(rel, "_cached_type", None)
                or getattr(rel, "__type__", None)
                or rel.__name__.upper()
            )
            return rel_type, getattr(rel, "__direction__", "outgoing"), [], set()
        if isinstance(rel, str) and rel:
            return rel, "outgoing", [], set()
        raise TypeError(
            "relationship must be a Relationship instance, AliasProxy, Relationship subclass, "
            f"or relationship type string, got {type(rel).__name__}"
        )

    @hybridmethod
    def create_relationship(
        self: Any,
        source: Node | AliasProxy[Any] | str,
        rel: Relationship | AliasProxy[Any] | type[Relationship] | str,
        target: Node | AliasProxy[Any] | str,
        *,
        variable: str | None = None,
    ) -> Query:
        """Creates a relationship between two nodes already bound in this query.

        Generates a `CREATE (source)-[:TYPE {props}]->(target)` clause using the
        aliases of nodes matched (or created) earlier in the same query. Node
        instances are referenced by their alias, and plain alias strings are also
        accepted.

        Relationship properties are always emitted as query parameters, never
        inlined as literals. An incoming relationship is emitted as
        `(target)<-[:TYPE]-(source)` from the target's perspective, and an
        undirected relationship is materialized as an outgoing edge from `source`
        to `target` because Cypher `CREATE` requires a direction.

        Args:
            source: Source node instance or bound alias string.
            rel: Relationship instance, Relationship subclass, or relationship type string.
            target: Target node instance or bound alias string.
            variable: Optional relationship variable alias, so the created edge can be
                projected in a following `RETURN` clause. When omitted, an explicitly
                supplied alias on a Relationship instance is used; auto-generated
                instance aliases are not emitted.

        Returns:
            The Query instance chained with the CREATE relationship clause.

        Raises:
            ValueError: If `source` or `target` is not bound earlier in the query;
                the message names the unbound alias.

        Example:
            >>> a, b = Person.alias("a"), Person.alias("b")
            >>> query = (
            ...     Query.match(a).where(a.id == 1)
            ...     .match(b).where(b.id == 2)
            ...     .create_relationship(a, Knows(since=2024), b)
            ... )
            >>> query.compile("cypher").statement
            'MATCH (a:Person {id: $__v0}) MATCH (b:Person {id: $__v1}) CREATE (a)-[:KNOWS {since: $__v2}]->(b)'
        """
        if isinstance(self, type):
            q = self()
        else:
            q = self
        source_alias = q._relationship_endpoint_alias(source, "source")
        target_alias = q._relationship_endpoint_alias(target, "target")
        rel_type, direction, properties, _ = q._relationship_creation_parts(rel)
        q._native.create_relationship(
            source_alias,
            rel_type,
            target_alias,
            direction,
            q._relationship_variable(rel, variable),
            properties,
        )
        return q

    @hybridmethod
    def merge_relationship(
        self: Any,
        source: Node | AliasProxy[Any] | str,
        rel: Relationship | AliasProxy[Any] | type[Relationship] | str,
        target: Node | AliasProxy[Any] | str,
        *,
        variable: str | None = None,
    ) -> Query:
        """Idempotently upserts a relationship between two nodes already bound in this query.

        Generates a `MERGE (source)-[:TYPE {key}]->(target)` clause, with
        `ON CREATE SET` / `ON MATCH SET` assignments for non-key relationship
        properties. Key selection follows the same native schema policy as node
        MERGE: a supplied primary key wins, then supplied unique fields, then all
        supplied properties. Default-filled values are written only on create.

        Incoming relationships are merged as `(target)<-[:TYPE]-(source)`, and
        undirected relationships are materialized as outgoing from `source` to
        `target`, because Cypher `MERGE` requires a direction.

        Args:
            source: Source node instance or bound alias string.
            rel: Relationship instance, Relationship subclass, or relationship type string.
            target: Target node instance or bound alias string.
            variable: Optional relationship variable alias. When omitted, an explicitly
                supplied alias on a Relationship instance is used. If non-key
                properties need `ON CREATE SET` / `ON MATCH SET`, the clause
                automatically falls back to the instance alias (or generates one for
                a Relationship class or type string) so callers do not have to name a
                variable.

        Returns:
            The Query instance chained with the MERGE relationship clause.

        Raises:
            ValueError: If `source` or `target` is not bound earlier in the query.
        """
        if isinstance(self, type):
            q = self()
        else:
            q = self
        source_alias = q._relationship_endpoint_alias(source, "source")
        target_alias = q._relationship_endpoint_alias(target, "target")
        rel_type, direction, properties, defaulted = q._relationship_creation_parts(rel)

        key_props: list[tuple[str, Any]] = []
        shared_props: list[tuple[str, Any]] = []
        create_props: list[tuple[str, Any]] = []
        if properties:
            if isinstance(rel, Relationship):
                supplied = [name for name, _ in properties]
                key_names = set(_native_merge_key_fields(type(rel), supplied, defaulted))
            else:
                key_names = {name for name, _ in properties}
            key_props = [(k, v) for k, v in properties if k in key_names]
            shared_props = [
                (k, v) for k, v in properties if k not in key_names and k not in defaulted
            ]
            create_props = [(k, v) for k, v in properties if k in defaulted]

        variable_for_merge = q._relationship_variable(rel, variable)
        if variable_for_merge is None and (shared_props or create_props):
            variable_for_merge = q._relationship_set_variable(rel, rel_type, variable)

        q._native.merge_relationship(
            source_alias,
            rel_type,
            target_alias,
            direction,
            variable_for_merge,
            (key_props, shared_props, create_props),
        )
        return q

    @hybridmethod
    def optional_match(
        self: Any,
        node_or_type: Node | AliasProxy[Any] | type[Any] | str | None = None,
        labels: list[str] | str | LabelExpr | None = None,
        variable: str | None = None,
    ) -> Query:
        """Starts or appends an OPTIONAL MATCH clause.

        Args:
            node_or_type: Optional Node instance, subclass, or variable alias.
            labels: Optional label expression, label, or list of labels.
            variable: Optional variable alias name.

        Returns:
            The Query instance initialized or chained with the OPTIONAL MATCH clause.
        """
        if isinstance(self, type):
            q = self()
        else:
            q = self
        q._start_match_clause(optional=True)
        if node_or_type is not None or labels is not None or variable is not None:
            q.node(node_or_type, labels=labels, variable=variable)
        return q

    @hybridmethod
    def call(
        self: Query | type[Query],
        procedure_name: str,
        *args: _ProcedureArg,
        **kwargs: _ProcedureArg,
    ) -> Query:
        """Starts or appends a vendor procedure call (e.g. APOC or GDS).

        The call joins the clause pipeline where it is written: a preceding
        ``MATCH`` keeps its bindings and a following ``return_()``, ``with_()`` or
        ``where()`` sees the yielded names. A call with no other clause compiles
        to the standalone ``CALL`` statement it always did.

        Args:
            procedure_name: Dotted procedure name (e.g. 'apoc.path.expandConfig' or
                'db.labels'). Every segment is an identifier, so the name can never
                carry statement text.
            *args: Positional literal arguments. They are bound as parameters; an
                expression object is not accepted here. A ``list``, ``tuple`` or
                ``dict`` variable is accepted and bound as a list or dict; a
                ``str`` stays a scalar.
            **kwargs: Named parameter key-value pairs, appended after the positional
                arguments in the order they are written.

        Returns:
            The Query instance initialized or chained with the procedure call.
        """
        if isinstance(self, type):
            q = self()
        else:
            q = self
        arg_literals: tuple[object, ...] = tuple(_procedure_argument(value) for value in args)
        kwarg_values: dict[str, object] = {
            key: _procedure_argument(value) for key, value in kwargs.items()
        }
        q._native.call_procedure(procedure_name, arg_literals, kwarg_values)
        return q

    @hybridmethod
    def call_subquery(
        self: Query | type[Query],
        subquery: Query,
        *,
        import_vars: Sequence[str] = (),
        in_transactions: bool = False,
        batch_size: int | None = None,
    ) -> Query:
        """Starts or appends an anonymous `CALL { ... }` subquery clause.

        The subquery body sees only the outer variables named in ``import_vars``;
        its RETURN columns become names that later clauses may read. A write-only
        body with no RETURN is a unit subquery and binds nothing. Every RETURN
        column in a returning body needs an explicit alias and the body may not
        use ``RETURN *``. A ``where()`` written after ``call_subquery()``
        filters the call's rows before the next clause.

        Args:
            subquery: The complete query to run inside the CALL subquery.
            import_vars: Outer variable names to make visible inside the body.
            in_transactions: Runs the body in batched sub-transactions. Neo4j
                accepts this only in an implicit (auto-commit) transaction.
            batch_size: Rows per batch for ``IN TRANSACTIONS``. It must be a
                positive integer and is only valid with ``in_transactions``.

        Returns:
            The Query instance chained with the CALL subquery clause.
        """
        if isinstance(self, type):
            q = self()
        else:
            q = self
        q._native.call_subquery(
            subquery,
            [str(name) for name in import_vars],
            in_transactions,
            batch_size,
        )
        return q

    @hybridmethod
    def vector_search(
        self: Any,
        index_or_model: str | Any,
        query_vector: list[float],
        k: int = 10,
        yield_node: str = "node",
        yield_score: str = "score",
        dialect: str = "cypher",
    ) -> Query:
        """Starts or appends a vector index search procedure call.

        For openCypher / Neo4j 5+, emits:
            `CALL db.index.vector.queryNodes(index_name, k, query_vector) YIELD node, score`
            and `db.index.vector.queryRelationships` when the target is a Relationship.

        For Memgraph (v3.2+), emits:
            `CALL vector_search.search(index_name, k, query_vector) YIELD node, similarity AS score`

        Args:
            index_or_model: Target vector index name (str) or a Node / Relationship model class declaring a VectorProperty.
            query_vector: Dense embedding vector to query with (list of floats).
            k: Top-k nearest neighbors to retrieve (default: 10).
            yield_node: Yielded variable alias for the matched entity node (default: 'node').
            yield_score: Yielded variable alias for the similarity score (default: 'score').
            dialect: Query dialect ('cypher', 'memgraph', etc.). Defaults to 'cypher'.

        Returns:
            The Query instance chained with the vector search procedure call and YIELD clause.
        """
        index_name: str
        is_relationship = False
        if isinstance(index_or_model, str):
            from voyager_ogm.schema import SchemaRegistry, canonical_vector_index_name

            reg = SchemaRegistry.global_registry()
            rel_schema = (
                reg.get_relationship(index_or_model)
                if reg.has_relationship(index_or_model)
                else None
            )
            node_schema = (
                None
                if rel_schema is not None
                else (reg.get_node(index_or_model) if reg.has_node(index_or_model) else None)
            )
            schema = rel_schema if rel_schema is not None else node_schema
            if schema is not None:
                is_relationship = rel_schema is not None
                vec_field = next(
                    (
                        f
                        for f in schema.get("fields", {}).values()
                        if f.get("index_type") == "VECTOR" or f.get("dimensions") is not None
                    ),
                    None,
                )
                if vec_field and vec_field.get("index_name"):
                    index_name = vec_field["index_name"]
                elif vec_field:
                    label = (
                        schema.get("type_name", index_or_model)
                        if is_relationship
                        else schema.get("labels", [index_or_model])[0]
                    )
                    index_name = canonical_vector_index_name(
                        label, vec_field["name"], dialect=dialect
                    )
                else:
                    index_name = index_or_model
            else:
                index_name = index_or_model
        elif hasattr(index_or_model, "_schema_fields"):
            from voyager_ogm.schema import (
                _is_relationship_model,
                canonical_vector_index_name,
            )

            is_relationship = _is_relationship_model(index_or_model)
            fields = getattr(index_or_model, "_schema_fields", {})
            vec_prop = None
            for f in fields.values():
                if getattr(f, "index_type", None) == "VECTOR" or hasattr(f, "dimensions"):
                    vec_prop = f
                    break
            if vec_prop is not None and getattr(vec_prop, "index_name", None):
                index_name = vec_prop.index_name
            else:
                if is_relationship:
                    label = getattr(
                        index_or_model,
                        "_cached_type",
                        getattr(
                            index_or_model,
                            "__type__",
                            getattr(index_or_model, "__name__", "REL").upper(),
                        ),
                    )
                else:
                    label = getattr(
                        index_or_model,
                        "_cached_label",
                        getattr(index_or_model, "__name__", "Node"),
                    )
                prop_name = getattr(vec_prop, "name", "embedding") if vec_prop else "embedding"
                index_name = canonical_vector_index_name(label, prop_name, dialect=dialect)
        else:
            index_name = str(index_or_model)

        if isinstance(self, type):
            q = self()
        else:
            q = self

        yielded = "relationship" if is_relationship else "node"
        node_yield = f"{yielded} AS {yield_node}" if yield_node != yielded else yielded
        if dialect.lower() == "memgraph":
            score_yield = (
                f"similarity AS {yield_score}" if yield_score != "similarity" else "similarity"
            )
            procedure = "vector_search.search_edges" if is_relationship else "vector_search.search"
            return q.call(procedure, index_name, k, query_vector).yield_(node_yield, score_yield)

        score_yield = f"score AS {yield_score}" if yield_score != "score" else "score"
        procedure = (
            "db.index.vector.queryRelationships"
            if is_relationship
            else "db.index.vector.queryNodes"
        )
        return q.call(procedure, index_name, k, query_vector).yield_(node_yield, score_yield)

    @hybridmethod
    def fulltext_search(
        self: Any,
        index_or_model: str | Any,
        query_string: str,
        yield_node: str = "node",
        yield_score: str = "score",
        dialect: str = "cypher",
    ) -> Query:
        """Starts or appends a full-text search procedure call.

        Supports cross-dialect execution:
        - openCypher / Neo4j 5+:
            - Node: `CALL db.index.fulltext.queryNodes(index_name, query_string) YIELD node, score`
            - Rel: `CALL db.index.fulltext.queryRelationships(index_name, query_string) YIELD relationship AS node, score`
        - Memgraph (MAGE Tantivy):
            - Node: `CALL text_search.search_all(index_name, query_string) YIELD node, score` (or `text_search.search` for field queries)
            - Rel: `CALL text_search.search_all_edges(index_name, query_string) YIELD edge AS node, score` (or `text_search.search_edges`)
        - FalkorDB (RediSearch):
            - Node: `CALL db.idx.fulltext.queryNodes(label, query_string) YIELD node, score`
            - Rel: `CALL db.idx.fulltext.queryRelationships(rel_type, query_string) YIELD relationship AS node, score`

        Args:
            index_or_model: Target index name (str) or a Node / Relationship model class.
            query_string: Full-text search term or expression (e.g. 'search phrase').
            yield_node: Yielded variable alias for the matched entity (default: 'node').
            yield_score: Yielded variable alias for the relevance score (default: 'score').
            dialect: Query dialect ('cypher', 'memgraph', 'falkordb', etc.). Defaults to 'cypher'.

        Returns:
            The Query instance chained with the full-text search procedure call and YIELD clause.
        """
        is_rel, target_name, falkordb_target, target_props = _resolve_fulltext_target(
            index_or_model, dialect=dialect
        )

        if isinstance(self, type):
            q = self()
        else:
            q = self

        q._native.fulltext_search(
            dialect,
            is_rel,
            target_name,
            falkordb_target,
            query_string,
            target_props,
            yield_node,
            yield_score,
        )
        return q

    # Ergonomic alias for fulltext_search
    text_search = fulltext_search

    @hybridmethod
    def unwind(self: Any, batch_param: str, alias: str = "row") -> Query:
        """Starts or appends an UNWIND batch expansion clause: `UNWIND $batch_param AS alias`.

        Args:
            batch_param: Name of the parameter list (e.g. 'batch').
            alias: Row alias name (default: 'row').

        Returns:
            The Query instance initialized or chained with the UNWIND clause.
        """
        if isinstance(self, type):
            q = self()
        else:
            q = self
        param_clean = batch_param.lstrip("$")
        q._native.unwind(param_clean, alias)
        return q

    @hybridmethod
    def load_csv(
        self: Any,
        url: str,
        with_headers: bool = True,
        alias: str = "row",
    ) -> Query:
        """Starts or appends a LOAD CSV file ingestion clause: `LOAD CSV [WITH HEADERS] FROM url AS alias`.

        Args:
            url: File URL or path (e.g. 'file:///persons.csv').
            with_headers: Whether to parse the first line as column header keys (default: True).
            alias: Row alias variable name (default: 'row').

        Returns:
            The Query instance initialized or chained with the LOAD CSV clause.
        """
        if isinstance(self, type):
            q = self()
        else:
            q = self
        q._native.load_csv(url, with_headers, alias)
        return q

    def yield_(self, *yield_items: str) -> Query:
        """Yields columns from a procedure call.

        Each item is a procedure output name, or ``'<name> AS <alias>'`` to
        rename it. The yielded names (the alias when given) are the names later
        clauses can read; an un-yielded name is not in scope.

        Args:
            *yield_items: Names of the procedure result columns to yield.

        Returns:
            The Query instance for fluent chaining.
        """
        self._native.yield_items(list(yield_items))
        return self

    def node(
        self,
        node_or_var: Node | AliasProxy[Any] | type[Any] | str | None = None,
        labels: list[str] | str | LabelExpr | None = None,
        variable: str | None = None,
    ) -> Query:
        """Appends a node pattern to the query path.

        Args:
            node_or_var: Node instance, AliasProxy, Node subclass, variable alias string, or None.
            labels: Optional label expression, label, or list of labels when `node_or_var` is a variable name.
            variable: Optional variable alias name.

        Returns:
            The Query instance for fluent chaining.

        Example:
            >>> query = Query.match(Person.alias("p"))
            >>> query = query.node("p", labels=["Person", "Actor"])
            >>> query = query.node("p", labels=label("Person") | label("Company"))
        """
        if variable is not None and node_or_var is None:
            node_or_var = variable
        if isinstance(labels, LabelExpr):
            if isinstance(node_or_var, (Node, AliasProxy)) or (
                isinstance(node_or_var, type) and issubclass(node_or_var, Node)
            ):
                _raise_label_expr_conflict("a Node model class or alias")
            alias = node_or_var if isinstance(node_or_var, str) else None
            self._native.node_label_expr(labels.to_spec(), alias)
            return self
        mode = self._native.clause_mode()
        if isinstance(node_or_var, AliasProxy):
            lbls = node_or_var.labels
            alias = variable or node_or_var._alias
            self._native.node(alias, lbls)
        elif isinstance(node_or_var, Node):
            raw_lbls = getattr(node_or_var, "_cached_labels", None)
            lbls = list(raw_lbls) if raw_lbls is not None else list(node_or_var.class_labels)
            alias = variable or node_or_var._alias
            if mode == "create":
                if self._native.is_variable_declared(alias):
                    self._native.node(alias, lbls)
                else:
                    props = self._extract_instance_properties(node_or_var)
                    self._native.node(alias, lbls, props)
            elif mode == "merge":
                key_props, other_props, default_props = self._extract_merge_properties(node_or_var)
                self._native.node(alias, lbls, key_props)
                for prop_name, prop_val in other_props:
                    self._native.on_create_and_match_set(alias, prop_name, prop_val)
                for prop_name, prop_val in default_props:
                    self._native.on_create_set(alias, prop_name, prop_val)
            else:
                self._native.node(alias, lbls)
        elif isinstance(node_or_var, type) and issubclass(node_or_var, Node):
            raw_lbls = getattr(node_or_var, "_cached_labels", None)
            lbls = (
                list(raw_lbls)
                if raw_lbls is not None
                else getattr(node_or_var, "__labels__", [node_or_var.__name__])
            )
            cached_label = getattr(
                node_or_var,
                "_cached_label",
                lbls[0] if lbls else node_or_var.__name__,
            )
            alias = variable or _get_next_alias(cached_label)
            self._native.node(alias, lbls)
        elif isinstance(node_or_var, str):
            lbls = [labels] if isinstance(labels, str) else (labels or [])
            self._native.node(node_or_var, lbls)
        elif labels is not None:
            lbls = [labels] if isinstance(labels, str) else labels
            self._native.node(None, lbls)
        else:
            self._native.node(None, [])
        return self

    def _extract_rel_info(
        self,
        rel: Relationship | AliasProxy[Any] | type[Relationship] | str | list[str] | None,
        var: str | None,
        edge_type: str | list[str] | None = None,
        variable: str | None = None,
    ) -> tuple[list[str], str | None, list[tuple[str, Any]] | None]:
        actual_rel = rel if rel is not None else edge_type
        actual_var = var if var is not None else variable
        mode = self._native.clause_mode()
        if isinstance(actual_rel, AliasProxy):
            cached_types = getattr(actual_rel._model_cls, "_cached_types", None)
            types = cached_types or [actual_rel.edge_type]
            alias = actual_var or actual_rel._alias
            return types, alias, None
        elif isinstance(actual_rel, Relationship):
            cached_types = getattr(actual_rel, "_cached_types", None)
            types = cached_types or [actual_rel.edge_type]
            alias = actual_var or actual_rel._alias
            props = None
            if mode in ("create", "merge"):
                props = self._extract_instance_properties(actual_rel)
            return types, alias, props
        elif isinstance(actual_rel, type) and issubclass(actual_rel, Relationship):
            cached_types = getattr(actual_rel, "_cached_types", None)
            if cached_types is not None:
                cached_type = getattr(
                    actual_rel,
                    "_cached_type",
                    cached_types[0] if cached_types else actual_rel.__name__.upper(),
                )
                alias = actual_var or _get_next_alias(cached_type)
                return cached_types, alias, None
            instance = actual_rel()
            alias = actual_var or instance.alias
            return [instance.edge_type], alias, None
        elif isinstance(actual_rel, str):
            return [actual_rel], actual_var, None
        elif isinstance(actual_rel, list):
            return actual_rel, actual_var, None
        return [], actual_var, None

    def to(
        self,
        rel: Relationship
        | AliasProxy[Any]
        | type[Relationship]
        | str
        | list[str]
        | LabelExpr
        | None = None,
        var: str | None = None,
        *,
        edge_type: str | list[str] | LabelExpr | None = None,
        variable: str | None = None,
    ) -> Query:
        """Appends an outgoing relationship traversal `-[r:TYPE]->`.

        Args:
            rel: Relationship model, subclass, edge type string, list of types, or LabelExpr.
            var: Optional variable alias for the relationship edge.
            edge_type: Keyword argument alias for `rel`.
            variable: Keyword argument alias for `var`.

        Returns:
            The Query instance for fluent chaining.
        """
        if isinstance(rel, LabelExpr):
            if edge_type is not None:
                _raise_label_expr_conflict("a Relationship model, alias, or edge_type value")
            self._native.out_label_expr(rel.to_spec(), var if var is not None else variable)
            return self
        if isinstance(edge_type, LabelExpr):
            if rel is not None:
                _raise_label_expr_conflict(_relationship_conflict_detail(rel))
            self._native.out_label_expr(edge_type.to_spec(), var if var is not None else variable)
            return self
        types, edge_var, props = self._extract_rel_info(
            rel, var, edge_type=edge_type, variable=variable
        )
        self._native.to(types, edge_var, props)
        return self

    def from_(
        self,
        rel: Relationship
        | AliasProxy[Any]
        | type[Relationship]
        | str
        | list[str]
        | LabelExpr
        | None = None,
        var: str | None = None,
        *,
        edge_type: str | list[str] | LabelExpr | None = None,
        variable: str | None = None,
    ) -> Query:
        """Appends an incoming relationship traversal `<-[r:TYPE]-`.

        Args:
            rel: Relationship model, subclass, edge type string, list of types, or LabelExpr.
            var: Optional variable alias for the relationship edge.
            edge_type: Keyword argument alias for `rel`.
            variable: Keyword argument alias for `var`.

        Returns:
            The Query instance for fluent chaining.
        """
        if isinstance(rel, LabelExpr):
            if edge_type is not None:
                _raise_label_expr_conflict("a Relationship model, alias, or edge_type value")
            self._native.in_label_expr(rel.to_spec(), var if var is not None else variable)
            return self
        if isinstance(edge_type, LabelExpr):
            if rel is not None:
                _raise_label_expr_conflict(_relationship_conflict_detail(rel))
            self._native.in_label_expr(edge_type.to_spec(), var if var is not None else variable)
            return self
        types, edge_var, props = self._extract_rel_info(
            rel, var, edge_type=edge_type, variable=variable
        )
        self._native.from_edge(types, edge_var, props)
        return self

    def edge(
        self,
        rel: Relationship
        | AliasProxy[Any]
        | type[Relationship]
        | str
        | list[str]
        | LabelExpr
        | None = None,
        var: str | None = None,
        *,
        edge_type: str | list[str] | LabelExpr | None = None,
        variable: str | None = None,
    ) -> Query:
        """Appends an undirected relationship traversal `-[r:TYPE]-`.

        Args:
            rel: Relationship model, subclass, edge type string, list of types, or LabelExpr.
            var: Optional variable alias for the relationship edge.
            edge_type: Keyword argument alias for `rel`.
            variable: Keyword argument alias for `var`.

        Returns:
            The Query instance for fluent chaining.
        """
        if isinstance(rel, LabelExpr):
            if edge_type is not None:
                _raise_label_expr_conflict("a Relationship model, alias, or edge_type value")
            self._native.edge_label_expr(rel.to_spec(), var if var is not None else variable)
            return self
        if isinstance(edge_type, LabelExpr):
            if rel is not None:
                _raise_label_expr_conflict(_relationship_conflict_detail(rel))
            self._native.edge_label_expr(edge_type.to_spec(), var if var is not None else variable)
            return self
        types, edge_var, props = self._extract_rel_info(
            rel, var, edge_type=edge_type, variable=variable
        )
        self._native.edge(types, edge_var, props)
        return self

    def hops(
        self,
        min_hops: int | None = None,
        max_hops: int | str | None = None,
    ) -> Query:
        """Sets variable-length path repetition (e.g. `*1..3`, `*2..`).

        Args:
            min_hops: Minimum number of relationship hops (e.g. 1). None defaults to 1 when max_hops is given.
            max_hops: Maximum number of relationship hops (e.g. 3, or 'unbounded').

        Returns:
            The Query instance for fluent chaining.

        Note:
            On the ``duckpgq``/``duck_pgq`` dialect every quantifier other than
            ``hops(1, 1)`` is refused at compile time with
            ``UNSUPPORTED_FEATURE``, including fixed-length ``hops(n, n)`` with
            ``n > 1`` that previously compiled: DuckPGQ element pattern
            quantifiers omit the 0-hop self match and return deduplicated
            reachable endpoints instead of one row per path, which differs
            from Cypher trail semantics data-dependently. An unbounded upper
            bound (for example ``hops(1, "unbounded")``) is refused with
            ``UNSUPPORTED_FEATURE`` as well. Write explicit single-hop
            relationships or use ``hops(1, 1)``.
        """
        if max_hops == "unbounded" or max_hops is None:
            max_val = None
        elif isinstance(max_hops, int):
            max_val = max_hops
        else:
            raise TypeError(
                f"expected an int, 'unbounded', or None for max_hops, got {type(max_hops).__name__}"
            )

        if min_hops is None and max_val is not None:
            min_hops = 1

        self._native.hops(min_hops, max_val)
        return self

    @hybridmethod
    def trail(self: Any, variable: str | None = None) -> Query:
        """Sets traversal search mode to TRAIL (edges cannot repeat, ISO GQL standard).

        Args:
            variable: Optional path variable name (e.g. 'p').

        Returns:
            The Query instance for fluent chaining.
        """
        if isinstance(self, type):
            q = self()
        else:
            q = self
        q._native.trail(variable)
        return q

    @hybridmethod
    def simple(self: Any, variable: str | None = None) -> Query:
        """Sets traversal search mode to SIMPLE (nodes cannot repeat, except closed cycle, ISO GQL standard).

        Args:
            variable: Optional path variable name (e.g. 'p').

        Returns:
            The Query instance for fluent chaining.
        """
        if isinstance(self, type):
            q = self()
        else:
            q = self
        q._native.simple(variable)
        return q

    @hybridmethod
    def acyclic(self: Any, variable: str | None = None) -> Query:
        """Sets traversal search mode to ACYCLIC (strictly no repeated vertices, ISO GQL standard).

        Args:
            variable: Optional path variable name (e.g. 'p').

        Returns:
            The Query instance for fluent chaining.
        """
        if isinstance(self, type):
            q = self()
        else:
            q = self
        q._native.acyclic(variable)
        return q

    @hybridmethod
    def walk(self: Any, variable: str | None = None) -> Query:
        """Sets traversal search mode to WALK (all repeated edges and nodes permitted, ISO GQL standard).

        Args:
            variable: Optional path variable name (e.g. 'p').

        Returns:
            The Query instance for fluent chaining.
        """
        if isinstance(self, type):
            q = self()
        else:
            q = self
        q._native.walk(variable)
        return q

    def path_variable(self, variable: str) -> Query:
        """Sets an explicit path variable alias (e.g. `p` in `p = TRAIL (...)`).

        Args:
            variable: Path variable alias string.

        Returns:
            The Query instance for fluent chaining.
        """
        self._native.path_variable(variable)
        return self

    def path_mode(self, mode: str) -> Query:
        """Sets the traversal search mode ('trail', 'simple', 'acyclic', 'walk', 'none').

        Args:
            mode: Search mode string.

        Returns:
            The Query instance for fluent chaining.
        """
        self._native.path_mode(mode)
        return self

    def pattern(self) -> Query:
        """Separates multiple graph patterns within the same MATCH or CREATE clause: `MATCH p1, p2, p3`.

        Returns:
            The Query instance for fluent chaining.
        """
        self._native.pattern()
        return self

    def where(self, *predicates: Any) -> Query:
        """Applies filter predicates to the current query path.

        Args:
            *predicates: Predicate expressions created via operator overloads, boolean combinations,
                or rich function expressions (e.g. `p.age >= 21`, `(p.age > 18) & (p.status == 'ACTIVE')`,
                `Query.exists(subquery)`).

        Returns:
            The Query instance for fluent chaining.

        Raises:
            ValueError: If called with no predicates or if invalid predicate in MERGE mode.
        """
        if not predicates:
            raise ValueError("where() requires at least one predicate condition")
        for raw_pred in predicates:
            _reject_aggregation(raw_pred)

        mode = self._native.clause_mode()
        if mode == "merge":
            merged_var = self._native.last_merged_variable()
            for raw_pred in predicates:
                pred = self._resolve_expr(raw_pred)
                folded = False
                if isinstance(pred, PredicateExpr):
                    if (
                        (merged_var is None or pred.target == merged_var)
                        and pred.op in ("=", "eq")
                        and not isinstance(pred.value, Expression)
                    ):
                        self._native.fold_merge_eq(pred.target, pred.field, pred.value)
                        folded = True
                elif isinstance(pred, BinaryExpr):
                    if (
                        isinstance(pred.left, PropExpr)
                        and pred.op in ("=", "eq")
                        and (merged_var is None or pred.left.target_alias == merged_var)
                        and isinstance(pred.right, LiteralExpr)
                    ):
                        self._native.fold_merge_eq(
                            pred.left.target_alias, pred.left.field_name, pred.right.value
                        )
                        folded = True
                if not folded:
                    raise ValueError(
                        "MERGE clause does not support WHERE predicates. "
                        "Use on_create_set() / on_match_set() or a preceding MATCH clause."
                    )
            return self

        for raw_pred in predicates:
            pred = self._resolve_expr(raw_pred)
            if isinstance(pred, PredicateExpr) and not isinstance(pred.value, Expression):
                self._native.where_property(pred.target, pred.field, pred.op, pred.value)
                continue
            native_expr = getattr(pred, "_native_expr", None)
            if native_expr is not None:
                self._native.where_expr(native_expr)
                continue
            if isinstance(pred, Expression) or hasattr(pred, "to_spec"):
                spec = pred.to_spec()
            elif isinstance(pred, PredicateExpr):
                spec = pred.to_spec()
            else:
                spec = to_expression(pred).to_spec()

            self._native.where_expr(spec)
        return self

    def to_spec(self) -> dict[str, Any]:
        """Serialises this query into a Query Spec v1 document.

        The returned dictionary is JSON-serialisable (arrays are Python lists)
        and validates against ``spec/query_spec.v1.schema.json``. It describes
        the query before optimisation: ``compile(..., optimize=True)`` may
        produce a different statement from the exported document. Compiling it
        with :func:`voyager_ogm.compile_query_from_spec` produces the same
        statement and parameters as an unoptimised :meth:`compile` for every
        supported dialect.

        Non-finite float literals are returned as ``{"$voyager_float": ...}``
        sentinel objects.

        Returns:
            A Query Spec v1 document with ``spec_version`` and the current
            ``spec_revision`` at the root.

        A standalone procedure call exports as a root ``"call"`` document; a
        call inside a pipeline exports as a ``{"call": ...}`` pipeline item.

        Raises:
            VoyagerError: With code ``UNSUPPORTED_FEATURE`` when the query uses a
                construct Query Spec v1 cannot represent without changing its
                meaning, or with ``INVALID_CLAUSE`` when the query cannot be
                built (for example a pipeline that ends in a procedure call).
            VoyagerInputValueError: With code ``INVALID_INPUT`` when a literal
                map's only key is the reserved ``$voyager_float`` key (whatever
                its value, including nested inside a list or map). Dialect
                limitations are reported by :meth:`compile`, not here.
        """
        return self._native.to_spec_dict()

    def _to_native_builder(self) -> NativeQueryBuilder:
        """Returns the internal native query builder handle for subquery embedding."""
        return self._native

    def to_spec_dict(self) -> dict[str, Any]:
        """Alias for :meth:`to_spec` returning a Query Spec v1 document."""
        return self.to_spec()

    def to_json(self, **json_kwargs: Any) -> str:
        """Serialises this query into a Query Spec v1 JSON string.

        Non-finite floats (``NaN``, ``Infinity``, ``-Infinity``) are encoded as
        ``{"$voyager_float": ...}`` sentinels so the output is always valid JSON
        accepted by ``voyager compile`` and ``compile_query_from_spec``. A
        literal map whose only key is the reserved ``$voyager_float`` key raises
        :class:`VoyagerInputValueError` with code ``INVALID_INPUT``.

        Args:
            **json_kwargs: Keyword arguments forwarded to :func:`json.dumps`.

        Returns:
            The JSON text of :meth:`to_spec`.
        """
        import json

        kwargs: dict[str, Any] = {"allow_nan": False}
        kwargs.update(json_kwargs)
        return json.dumps(self.to_spec(), **kwargs)

    def where_not(self, *predicates: Any) -> Query:
        """Applies negated filter predicates `NOT (pred)` to the current query path.

        Args:
            *predicates: Predicate expressions to negate.

        Returns:
            The Query instance for fluent chaining.

        Raises:
            ValueError: If called with no predicates or if called in MERGE mode.
        """
        if not predicates:
            raise ValueError("where_not() requires at least one predicate condition")
        for raw_pred in predicates:
            _reject_aggregation(raw_pred)
        if self._native.clause_mode() == "merge":
            raise ValueError(
                "MERGE clause does not support WHERE predicates. "
                "Use on_create_set() / on_match_set() or a preceding MATCH clause."
            )
        for raw_pred in predicates:
            pred = self._resolve_expr(raw_pred)
            expr = to_expression(pred)
            not_expr = ~expr
            native_expr = getattr(not_expr, "_native_expr", None)
            if native_expr is not None:
                self._native.where_expr(native_expr)
            else:
                self._native.where_expr(not_expr.to_spec())
        return self

    def _apply_set_items(
        self,
        method_name: str,
        native_call: Any,
        assignments: tuple[Any, ...],
        kwargs: dict[str, Any],
    ) -> None:
        forms_msg = _supported_set_forms_message(method_name)
        for raw_assign in assignments:
            _reject_aggregation(raw_assign)
            assign = (
                self._resolve_expr(raw_assign)
                if isinstance(raw_assign, (PredicateExpr, Expression, Mapped, BoundField))
                else raw_assign
            )
            if (
                isinstance(assign, PredicateExpr)
                and assign.op in ("eq", "==")
                and bool(getattr(assign, "target", None) and str(assign.target).strip())
                and bool(getattr(assign, "field", None) and str(assign.field).strip())
            ):
                _reject_aggregation(assign.value)
                native_call(assign.target, assign.field, assign.value)
            elif isinstance(assign, Node):
                # A Node with no changed fields has nothing to write; that is not
                # a dropped assignment, so it stays a no-op as before.
                target_alias = assign.alias
                if not self._native.is_variable_declared(target_alias):
                    target_alias = self._resolve_model_alias(type(assign))
                names = self._db_property_names(assign)
                defaulted = set(getattr(assign, "_defaulted_fields", set()))
                for field_name, val in assign.dirty_fields.items():
                    if field_name in defaulted:
                        # Values filled from declared defaults are create-only
                        # (see the MERGE path); subsetting an existing pattern
                        # must not overwrite the stored value with them.
                        continue
                    _reject_aggregation(val)
                    native_call(target_alias, names.get(field_name, field_name), val)
            else:
                raise VoyagerError(
                    f"Invalid argument {raw_assign!r}. {forms_msg}",
                    code="INVALID_CLAUSE",
                )

        for key, val in kwargs.items():
            _reject_aggregation(val)
            parts = key.split(".")
            if len(parts) != 2 or not parts[0].strip() or not parts[1].strip():
                raise VoyagerError(
                    f"Invalid argument {key}={val!r}. {forms_msg}",
                    code="INVALID_CLAUSE",
                )
            var, prop = parts[0], parts[1]
            native_call(var, prop, val)

    def on_create_set(self, *assignments: PredicateExpr | Node, **kwargs: Any) -> Query:
        """Adds ON CREATE SET property assignments to the active MERGE block.

        Args:
            *assignments: PredicateExpr assignments (e.g. `p.created_at == 2026`) or
                Node instances with dirty tracked fields.
            **kwargs: Property assignments for the active node (e.g. `{"p.created_at": 2026}`).

        Returns:
            The Query instance for fluent chaining.
        """
        self._apply_set_items("on_create_set", self._native.on_create_set, assignments, kwargs)
        return self

    def on_match_set(self, *assignments: PredicateExpr | Node, **kwargs: Any) -> Query:
        """Adds ON MATCH SET property assignments to the active MERGE block.

        Args:
            *assignments: PredicateExpr assignments (e.g. `p.updated_at == 2026`) or
                Node instances with dirty tracked fields.
            **kwargs: Property assignments for the active node (e.g. `{"p.updated_at": 2026}`).

        Returns:
            The Query instance for fluent chaining.
        """
        self._apply_set_items("on_match_set", self._native.on_match_set, assignments, kwargs)
        return self

    def set(self, *assignments: PredicateExpr | Node, **kwargs: Any) -> Query:
        """Adds SET property assignments to the active statement.

        Args:
            *assignments: PredicateExpr assignments (e.g. `p.status == 'ACTIVE'`) or
                Node instances with dirty tracked fields.
            **kwargs: Property assignments (e.g. `{"p.status": "ACTIVE"}`).

        Returns:
            The Query instance for fluent chaining.
        """
        self._apply_set_items("set", self._native.set_property, assignments, kwargs)
        return self

    def set_merge(
        self, target: Node | AliasProxy[Any] | str, val_map: dict[str, Any] | Any
    ) -> Query:
        """Adds a SET target += map merge assignment to the active statement.

        Args:
            target: Node instance, AliasProxy, or entity variable string.
            val_map: Map/dictionary of properties to merge, or a map expression.

        Returns:
            The Query instance for fluent chaining.
        """
        _reject_aggregation(val_map)
        var = target.alias if isinstance(target, (Node, AliasProxy)) else str(target)
        self._native.set_merge(var, val_map)
        return self

    def delete(self, *targets: Node | Relationship | AliasProxy[Any] | str) -> Query:
        """Adds a DELETE clause for one or more entity variables.

        Args:
            *targets: Node instances, Relationship instances, AliasProxy, or variable strings.

        Returns:
            The Query instance for fluent chaining.
        """
        names: list[str] = []
        for t in targets:
            if isinstance(t, (Node, Relationship, AliasProxy)):
                names.append(t.alias)
            else:
                names.append(str(t))
        self._native.delete(names)
        return self

    def detach_delete(self, *targets: Node | Relationship | AliasProxy[Any] | str) -> Query:
        """Adds a DETACH DELETE clause for one or more entity variables.

        Args:
            *targets: Node instances, Relationship instances, AliasProxy, or variable strings.

        Returns:
            The Query instance for fluent chaining.
        """
        names: list[str] = []
        for t in targets:
            if isinstance(t, (Node, Relationship, AliasProxy)):
                names.append(t.alias)
            else:
                names.append(str(t))
        self._native.detach_delete(names)
        return self

    def remove(self, *properties: BoundField[Any] | PropExpr | Mapped[Any] | str) -> Query:
        """Adds a REMOVE clause for one or more property fields.

        Args:
            *properties: BoundField, PropExpr, class-level Mapped fields, or
                property strings ('var.prop').

        Returns:
            The Query instance for fluent chaining.

        Raises:
            VoyagerError: With code ``INVALID_CLAUSE`` if an argument is not a
                property reference (for example a non-dotted string or an
                arbitrary expression).
        """
        for raw_prop in properties:
            _reject_aggregation(raw_prop)
            resolved = self._resolve_expr(raw_prop)
            if isinstance(resolved, (BoundField, PropExpr)):
                var = resolved.target_alias
                prop_name = resolved.field_name
                if not var.strip() or not prop_name.strip():
                    raise VoyagerError(
                        f"Invalid argument {raw_prop!r} in remove(): expected a property "
                        "reference such as p.prop, prop('p', 'prop'), or 'p.prop'.",
                        code="INVALID_CLAUSE",
                    )
                self._native.remove_property(var, prop_name)
            elif isinstance(resolved, str) and "." in resolved:
                var, prop_name = resolved.split(".", 1)
                if not var.strip() or not prop_name.strip():
                    raise VoyagerError(
                        f"Invalid argument {raw_prop!r} in remove(): expected a non-empty "
                        "'var.prop' property reference.",
                        code="INVALID_CLAUSE",
                    )
                self._native.remove_property(var, prop_name)
            else:
                raise VoyagerError(
                    f"Invalid argument {raw_prop!r} in remove(): expected a property "
                    "reference such as p.prop, prop('p', 'prop'), or 'p.prop'.",
                    code="INVALID_CLAUSE",
                )
        return self

    def _project_aggregation(self, agg: AggregationExpr, alias: str | None) -> None:
        """Projects an aggregation, keeping the legacy target/field path."""
        if agg.expr is not None:
            nat = getattr(agg.expr, "_native_expr", None)
            expr_spec = agg.expr.to_spec() if nat is None else nat
            self._native.aggregate_expr(expr_spec, agg.func, alias)
            return
        self._native.aggregate(agg.target_alias, agg.field_name, agg.func, alias)

    def _project_field(self, field: Any, alias: str | None = None) -> None:
        field = self._resolve_expr(field)
        if isinstance(field, WildcardExpr):
            if alias is not None:
                raise VoyagerError(
                    "the wildcard projection '*' cannot have an alias; project the wildcard on its own with STAR",
                    code="INVALID_CLAUSE",
                )
            self._native.wildcard()
            return
        if isinstance(field, tuple) and field and field[0] == "agg":
            if (
                len(field) != 4
                or not isinstance(field[1], _ExpressionBase)
                or not isinstance(field[2], str)
                or (field[3] is not None and not isinstance(field[3], str))
            ):
                raise VoyagerError(
                    "projection 'agg' expects exactly 4 elements "
                    '["agg", expression, func, alias] with an expression at '
                    "index 1, a string aggregation function at index 2, and a "
                    "string or null alias at index 3; use an AggregationExpr or "
                    "the typed aggregation methods for other forms",
                    code="INVALID_CLAUSE",
                )
            final_alias = alias if alias is not None else field[3]
            self._project_aggregation(
                AggregationExpr(field[1], func=cast(AggregationFunction, field[2])), final_alias
            )
            return
        if isinstance(field, AliasedExpr):
            final_alias = field.alias if alias is None else alias
            if isinstance(field.expr, WildcardExpr):
                raise VoyagerError(
                    "the wildcard projection '*' cannot have an alias; project the wildcard on its own with STAR",
                    code="INVALID_CLAUSE",
                )
            if isinstance(field.expr, AggregationExpr):
                self._project_aggregation(field.expr, final_alias)
                return
            nat = getattr(field.expr, "_native_expr", None)
            expr_spec = field.expr.to_spec() if nat is None else nat
            self._native.select_expr(expr_spec, final_alias)
        elif isinstance(field, AggregationExpr):
            self._project_aggregation(field, alias)
        elif isinstance(field, BoundField):
            self._native.field(field.target_alias, field.field_name, alias)
        elif isinstance(field, Expression):
            nat = getattr(field, "_native_expr", None)
            expr_spec = field.to_spec() if nat is None else nat
            self._native.select_expr(expr_spec, alias)
        elif isinstance(field, Mapped) or (hasattr(field, "name") and not hasattr(field, "alias")):
            var_name = getattr(field, "target_alias", "") or ""
            name = getattr(field, "name", "") or ""
            self._native.field(var_name, name, alias)
        elif isinstance(field, str):
            if field.strip() == "*":
                if alias is not None:
                    raise VoyagerError(
                        "the wildcard projection '*' cannot have an alias; project the wildcard on its own with STAR",
                        code="INVALID_CLAUSE",
                    )
                self._native.wildcard()
                return
            parts = field.split()
            if len(parts) == 3 and parts[1].upper() == "AS":
                final_alias = alias or parts[2]
                if "." in parts[0]:
                    var_prop = parts[0].split(".", 1)
                    self._native.field(var_prop[0], var_prop[1], final_alias)
                else:
                    self._native.field(parts[0], "", final_alias)
            elif "." in parts[0]:
                var_prop = parts[0].split(".", 1)
                self._native.field(var_prop[0], var_prop[1], alias)
            else:
                self._native.field(parts[0], "", alias)
        elif isinstance(field, tuple):
            for part in field:
                _reject_wildcard(part)
            expr_obj = to_expression(field)
            nat = getattr(expr_obj, "_native_expr", None)
            expr_spec = expr_obj.to_spec() if nat is None else nat
            self._native.select_expr(expr_spec, alias)
        else:
            expr_obj = to_expression(field)
            nat = getattr(expr_obj, "_native_expr", None)
            expr_spec = expr_obj.to_spec() if nat is None else nat
            self._native.select_expr(expr_spec, alias)

    def with_(
        self,
        *fields: Any,
        distinct: bool = False,
        **aliased_fields: Any,
    ) -> Query:
        """Starts or appends an intermediate `WITH` projection pipeline.

        Args:
            *fields: Positional fields, expressions, or raw strings to project.
                ``STAR`` (or the bare string ``"*"``) projects every variable in
                scope and may be combined with extra items, for example
                ``with_(STAR, age=p.age)``. A Python tuple
                ``("agg", expression, func, alias)`` projects an aggregate over
                ``expression``; other ``"agg"``-headed tuples raise
                ``VoyagerError`` with code ``INVALID_CLAUSE``. A list is always
                bound as one literal value.
            distinct: If True, emits `WITH DISTINCT`.
            **aliased_fields: Keyword arguments mapping custom alias names to fields.

        Returns:
            The Query instance for fluent chaining.

        Raises:
            ValueError: If called with no projection fields.
            VoyagerError: With code ``INVALID_CLAUSE`` when an ``"agg"``-headed
                tuple is not the 4-element aggregate shape.

        Example:
            >>> query = (
            ...     Query.match(p)
            ...     .with_(p, age=p.age)
            ...     .where(p.age > 21)
            ...     .return_(p.name)
            ... )
        """
        if not fields and not aliased_fields:
            raise ValueError("with_() requires at least one projection field")

        self._native.with_()
        if distinct:
            self._native.distinct()

        for field in fields:
            self._project_field(field, None)

        for alias, field in aliased_fields.items():
            self._project_field(field, alias)

        return self

    def let_(self, *args: Any, **kwargs: Any) -> Query:
        """Adds a linear `LET var = expr` statement (native `LET` on `cypher_25` / `iso_gql`; `WITH *, expr AS var` on openCypher).

        Args:
            *args: Either `(var_name, expr)` or a dict mapping variable names to expressions.
            **kwargs: Keyword arguments mapping variable names to expressions.

        Returns:
            The Query instance for fluent chaining.

        Raises:
            ValueError: If called with no assignments or invalid positional arguments.
            VoyagerError: If the variable is already bound in scope; the
                openCypher lowering would duplicate an output column.

        Example:
            >>> query = Query.match(p)
            >>> query = query.let_(fullName=p.first_name + " " + p.last_name)
            >>> query = query.let_("total", p.salary * 1.1)
        """
        if not args and not kwargs:
            raise ValueError(
                "let_() requires at least one variable assignment (e.g. let_(var=expr) or let_('var', expr))"
            )
        if len(args) == 2:
            var_name = str(args[0])
            expr = to_expression(self._resolve_expr(args[1]))
            _reject_aggregation(expr)
            nat = getattr(expr, "_native_expr", None)
            expr_spec = expr.to_spec() if nat is None else nat
            self._native.let_(var_name, expr_spec)
        elif len(args) == 1:
            if not isinstance(args[0], dict):
                raise ValueError(
                    f"let_() single positional argument must be a dict of assignments, got {type(args[0]).__name__}"
                )
            for k, v in args[0].items():
                expr = to_expression(self._resolve_expr(v))
                _reject_aggregation(expr)
                nat = getattr(expr, "_native_expr", None)
                expr_spec = expr.to_spec() if nat is None else nat
                self._native.let_(k, expr_spec)
        elif len(args) > 2:
            raise ValueError(
                f"let_() accepts at most 2 positional arguments (var_name, expr), got {len(args)}"
            )

        for k, v in kwargs.items():
            expr = to_expression(self._resolve_expr(v))
            _reject_aggregation(expr)
            nat = getattr(expr, "_native_expr", None)
            expr_spec = expr.to_spec() if nat is None else nat
            self._native.let_(k, expr_spec)
        return self

    def linear_filter(self, *predicates: Any) -> Query:
        """Adds a linear `FILTER predicate` statement (native `FILTER` on `cypher_25` / `iso_gql`; `WHERE` or `WITH * WHERE` on openCypher).

        Note:
            To attach WHERE filter predicates to a preceding MATCH pattern, use `where()`.
            `linear_filter()` adds an independent linear record filtering clause.

        Args:
            *predicates: Predicate expressions.

        Returns:
            The Query instance for fluent chaining.

        Raises:
            ValueError: If called with no predicates.

        Example:
            >>> query = Query.match(p)
            >>> query = query.linear_filter(p.age > 21)
        """
        if not predicates:
            raise ValueError("linear_filter() requires at least one predicate expression")
        for raw_pred in predicates:
            pred = self._resolve_expr(raw_pred)
            _reject_aggregation(pred)
            nat = getattr(pred, "_native_expr", None)
            if nat is not None:
                self._native.filter_(nat)
            elif isinstance(pred, Expression) or hasattr(pred, "to_spec"):
                self._native.filter_(pred.to_spec())
            elif isinstance(pred, PredicateExpr):
                self._native.filter_(pred.to_spec())
            else:
                self._native.filter_(to_expression(pred).to_spec())
        return self

    # Ergonomic alias for ISO GQL FILTER statement
    filter_ = linear_filter

    def return_(
        self,
        *fields: Any,
        distinct: bool = False,
        **aliased_fields: Any,
    ) -> Query:
        """Initializes column projections for the RETURN clause.

        Args:
            *fields: Positional fields, expressions, or raw strings to project.
                ``STAR`` (or the bare string ``"*"``) returns every variable in
                scope and may be combined with extra items, for example
                ``return_(STAR, name=p.name)``. A Python tuple
                ``("agg", expression, func, alias)`` projects an aggregate over
                ``expression``; other ``"agg"``-headed tuples raise
                ``VoyagerError`` with code ``INVALID_CLAUSE``. A list is always
                bound as one literal value.
            distinct: If True, emits `RETURN DISTINCT`.
            **aliased_fields: Keyword arguments mapping custom alias names to fields.

        Returns:
            The Query instance for fluent chaining.

        Raises:
            VoyagerError: With code ``INVALID_CLAUSE`` when an ``"agg"``-headed
                tuple is not the 4-element aggregate shape.

        Example:
            >>> query = Query.match(p)
            >>> query = query.return_(p.name, p.age, distinct=True, user_city=p.city)
            >>> query = query.return_(fn.to_lower(p.name).as_("lower_name"), p.age + 5)
        """
        self._native.return_()
        _set_query_hidden_columns(self, ())
        if distinct:
            self._native.distinct()

        for field in fields:
            self._project_field(field, None)

        for alias, field in aliased_fields.items():
            self._project_field(field, alias)

        return self

    def distinct(self) -> Query:
        """Enables DISTINCT on the active RETURN or WITH clause.

        Returns:
            The Query instance for fluent chaining.
        """
        self._native.distinct()
        return self

    def order_by(self, field: Any, ascending: bool = True) -> Query:
        """Sorts the query results by a field or expression.

        Args:
            field: Field, expression, or property string to sort by. After
                ``union()``/``union_all()`` the field must name an output
                column exactly, such as ``order_by("name")``; a dotted
                column name such as ``order_by("a.b")`` is read as that
                column when the union exposes one.
            ascending: If True sorts ascending; if False sorts descending.

        Returns:
            The Query instance for fluent chaining.
        """
        field = self._resolve_expr(field)
        _reject_aggregation(field)
        if isinstance(field, BoundField):
            self._native.order_by(field.target_alias, field.field_name, ascending)
        elif isinstance(field, Expression) or hasattr(field, "to_spec"):
            nat = getattr(field, "_native_expr", None)
            expr_spec = field.to_spec() if nat is None else nat
            self._native.order_by_expr(expr_spec, ascending)
        elif isinstance(field, str) and "." in field and self._native.has_union():
            self._native.order_by(field, "", ascending)
        elif isinstance(field, str) and "." in field:
            var_prop = field.split(".", 1)
            self._native.order_by(var_prop[0], var_prop[1], ascending)
        elif isinstance(field, str):
            self._native.order_by(field, "", ascending)
        elif isinstance(field, tuple):
            self._native.order_by_expr(field, ascending)
        else:
            expr_obj = to_expression(field)
            nat = getattr(expr_obj, "_native_expr", None)
            expr_spec = expr_obj.to_spec() if nat is None else nat
            self._native.order_by_expr(expr_spec, ascending)
        return self

    def order_by_desc(self, field: Any) -> Query:
        """Sorts the query results descending.

        Args:
            field: Field, expression, or property string to sort by descending.

        Returns:
            The Query instance for fluent chaining.
        """
        return self.order_by(field, ascending=False)

    def limit(self, count: int | ParamExpr) -> Query:
        """Limits the maximum number of returned rows.

        Args:
            count: Maximum number of rows to return. A non-negative integer, or
                ``param("name")`` to bind the limit at execution time.

        Returns:
            The Query instance for fluent chaining.

        Raises:
            ValueError: If count is negative.
        """
        if isinstance(count, ParamExpr):
            self._native.limit_param(count.name)
            return self
        if count < 0:
            raise ValueError(f"limit count must be non-negative, got {count}")
        self._native.limit(count)
        return self

    def skip(self, count: int | ParamExpr) -> Query:
        """Skips the first N rows for pagination.

        Args:
            count: Number of rows to skip. A non-negative integer, or
                ``param("name")`` to bind the offset at execution time.

        Returns:
            The Query instance for fluent chaining.

        Raises:
            ValueError: If count is negative.
        """
        if isinstance(count, ParamExpr):
            self._native.skip_param(count.name)
            return self
        if count < 0:
            raise ValueError(f"skip count must be non-negative, got {count}")
        self._native.skip(count)
        return self

    def offset(self, count: int | ParamExpr) -> Query:
        """Skips the first N rows for pagination (SQL/GQL alias for skip).

        Args:
            count: Number of rows to skip. A non-negative integer, or
                ``param("name")`` to bind the offset at execution time.

        Returns:
            The Query instance for fluent chaining.

        Raises:
            ValueError: If count is negative.
        """
        if isinstance(count, ParamExpr):
            self._native.offset_param(count.name)
            return self
        if count < 0:
            raise ValueError(f"offset count must be non-negative, got {count}")
        return self.skip(count)

    def union(self, other: Query) -> Query:
        """Combines this query with ``other`` using ``UNION`` (deduplicated rows).

        Every branch must return the same output column names in the same order.
        Call :meth:`order_by`, :meth:`skip` or :meth:`limit` after the final
        ``union()`` to apply them to the combined result; a later ``union()`` or
        :meth:`union_all` call raises ``INVALID_CLAUSE``. A whole-union
        :meth:`order_by` names an output column only, for example
        ``order_by("name")``. Mixing ``union()`` and :meth:`union_all` in one
        chain raises ``INVALID_CLAUSE``. Branch variable scope is checked when
        the query is compiled, so a branch may read a variable imported by an
        enclosing ``CALL`` subquery.

        Args:
            other: A complete :class:`Query` whose final clause is ``RETURN``.

        Returns:
            This ``Query`` instance for fluent chaining.

        Raises:
            TypeError: If ``other`` is not a :class:`Query`.
        """
        if not isinstance(other, Query):
            raise TypeError(f"union() expects a Query, got {type(other).__name__}")
        self._native.union(other._native)
        _merge_union_hidden_columns(self, other)
        return self

    def union_all(self, other: Query) -> Query:
        """Combines this query with ``other`` using ``UNION ALL`` (duplicates kept).

        See :meth:`union` for the column-name rules and whole-union ordering.

        Args:
            other: A complete :class:`Query` whose final clause is ``RETURN``.

        Returns:
            This ``Query`` instance for fluent chaining.

        Raises:
            TypeError: If ``other`` is not a :class:`Query`.
        """
        if not isinstance(other, Query):
            raise TypeError(f"union_all() expects a Query, got {type(other).__name__}")
        self._native.union_all(other._native)
        _merge_union_hidden_columns(self, other)
        return self

    def optimize(self, level: str = "standard") -> Query:
        """Enables rule-based AST query optimization.

        Hoists single-node equality filters into inline node pattern property
        maps (`(p:Person {city: $__v0})`) only within the `MATCH` that owns the
        `WHERE` and when the variable is bound there (not by an earlier clause
        and not after a clause the rule cannot reason about), moves a
        single-hop relationship property equality with an inline non-null
        scalar literal into the edge pattern (`-[r:KNOWS {since: $__v0}]->`) only
        within the `MATCH` that owns the `WHERE`, and applies the same single-node equality pushdown inside
        eligible `EXISTS { ... }` and `COUNT { ... }` bodies whose every bound or
        mentioned name is fresh for the whole statement (not bound, projected,
        aliased or mentioned anywhere else in the statement, including other
        clauses, subqueries and UNION branches). It also pushes a conjunction of
        typed comparison, literal-list `IN` and node-label atoms from a pure
        pass-through `WITH`
        into its preceding `MATCH` when no target `WHERE` remains after the
        earlier predicate-pushdown pass (a single-node equality hoisted into an
        inline property map is allowed; any target `WHERE` still present blocks
        the push, and any `CALL` subquery or procedure `CALL` (with or without `YIELD`) before
        the target `MATCH` makes the rule refuse; relationship property
        comparisons stay allowed), simplifies boolean expressions, and prunes
        unreferenced intermediate variables. Python exposes only the optimization
        level, not per-rule toggles; use ``level='none'`` to disable all rules.

        Args:
            level: Optimization level ('none', 'standard', 'aggressive'). Defaults to 'standard'.

        Returns:
            The Query instance for fluent chaining.

        Example:
            >>> query = Query.match(p).where(p.city == "NY").optimize().return_(p.name)
            >>> query.compile("cypher").statement
            'MATCH (p:Person {city: $__v0}) RETURN p.name'
        """
        self._optimize = True
        self._optimization_level = level
        return self

    def compile(
        self,
        dialect: str = "cypher",
        graph_name: str | None = None,
        optimize: bool | None = None,
        optimization_level: str | None = None,
        engine: str | None = None,
        engine_version: str | None = None,
    ) -> CompiledQuery:
        """Compiles the AST query into a parameterized dialect query statement.

        Args:
            dialect: Target dialect name ('cypher', 'cypher_25', 'sql_pgq', 'iso_gql', 'age', 'apache_age').
            graph_name: Optional graph name for SQL:2023 PGQ or Apache AGE queries.
                A compiled Apache AGE statement keeps the graph name it was
                compiled with; a later ``Session(graph_name=...)`` does not
                re-target it, so pass the graph here (or execute an
                uncompiled ``Query`` through a session configured with
                ``graph_name``).
            optimize: Optional override to enable/disable AST optimization.
            optimization_level: Optional override for optimization level ('none', 'standard', 'aggressive').
            engine: Optional target engine profile name ('postgres_pgq', 'duck_pgq',
                'age', 'neo4j_community', 'neo4j_enterprise', 'memgraph',
                'falkordb') for engine-specific compile guards. With
                ``engine="memgraph"`` and the ``cypher`` dialect, a zoned time
                literal, an offset-less ``localtime`` outside ``HH:MM:SS``/exactly
                3 fractional digits/exactly 6 fractional digits, and a duration
                outside Memgraph's accepted day/time grammar raise
                ``UNSUPPORTED_FEATURE`` at compile time. With
                ``engine="falkordb"``, a ``UNION``/``UNION ALL`` inside a
                ``CALL { ... }`` subquery raises ``UNSUPPORTED_FEATURE`` unless
                ``engine_version`` names a fixed FalkorDB release (4.22.6 or later
                on the 4.x line, or 6.x in 6.0.0 <= v < 7.0.0); an affected,
                missing, unparseable, 5.x, 7.x or later, or otherwise unknown
                version fails closed, and the error says to pass a known fixed
                ``engine_version`` only if the server has been verified.
                The guard runs only when Voyager compiles a ``Query``; raw
                statement strings and precompiled ``CompiledQuery`` objects sent
                to a session are sent as written and are not AST-inspected.
                ``None`` (the default) keeps dialect emission unchanged.
            engine_version: Optional server version for version-gated engine
                guards, for example ``"4.22.6"``, ``"4.24.0"``, ``"6.0.4"`` or
                packed ``"42206"`` for FalkorDB. Ignored by guards that do not depend on
                the server version.

        Returns:
            CompiledQuery containing the parameterized statement and parameter map.

        Raises:
            ValueError: If the requested dialect is unsupported or graph_name is invalid.
            VoyagerError: With code ``UNSUPPORTED_FEATURE`` when an engine guard
                refuses a construct that the target engine rejects.

        Example:
            >>> compiled = query.compile("cypher", optimize=True)
        """
        if graph_name is not None:
            from voyager_ogm.bridge import validate_graph_name

            validate_graph_name(graph_name, dialect=dialect)

        from voyager_ogm.config import get_config

        cfg = get_config()
        if optimize is not None:
            opt = optimize
        elif self._optimize is not None:
            opt = self._optimize
        else:
            opt = cfg.optimize

        if optimization_level is not None:
            opt_level = optimization_level
        elif self._optimization_level is not None:
            opt_level = self._optimization_level
        else:
            opt_level = cfg.optimization_level

        res = self._native.compile(
            dialect,
            graph_name,
            optimize=opt,
            optimization_level=opt_level,
            engine=engine,
            engine_version=engine_version,
        )
        raw_cols = res.get("columns", [])
        hidden_tuple = _get_query_hidden_columns(self)
        hidden = set(hidden_tuple)
        cols = [
            ColumnMeta(name=c["name"], alias=c.get("alias"))
            for c in raw_cols
            if (c.get("alias") or c["name"]) not in hidden
        ]
        return CompiledQuery(
            statement=res["statement"],
            parameters=res["parameters"],
            execution_mode=res.get("execution_mode", "normal"),
            columns=cols,
            contains_mutation=res.get("contains_mutation"),
            contains_destructive_mutation=res.get("contains_destructive_mutation"),
            mutation_clause=res.get("mutation_clause"),
            destructive_clause=res.get("destructive_clause"),
            dialect=dialect,
            _hidden_columns=hidden_tuple,
        )

    def extract_topology(self) -> dict[str, Any]:
        """Extracts native graph topology (version, nodes, and edges) directly from the query AST.

        Returns:
            Dictionary containing 'version', 'nodes', and 'edges'.

        Example:
            >>> topo = query.extract_topology()
            >>> print(topo["version"], len(topo["nodes"]), len(topo["edges"]))
            1 1 0
        """
        return self._native.extract_topology()

    def validate(self, registry: Any = None) -> ConformanceReport:
        """Validates this query's AST topology against the registered schema.

        Args:
            registry: Optional SchemaRegistry or NativeSchemaRegistry. Defaults to global registry.

        Returns:
            ConformanceReport indicating whether the query conforms to the schema.

        Example:
            >>> q = Query.match(Person.alias("p")).to(ActedIn.alias("a")).node(Movie.alias("m"))
            >>> report = q.validate()
            >>> assert report.is_valid
        """
        native_reg = getattr(registry, "_native", registry)
        raw = self._native.validate(native_reg)
        diags = [
            ConformanceDiagnostic(
                severity=d["severity"],
                code=d["code"],
                message=d["message"],
                entity_id=d.get("entity_id"),
                suggestion=d.get("suggestion"),
            )
            for d in raw.get("diagnostics", [])
        ]
        return ConformanceReport(
            is_valid=raw.get("is_valid", True),
            diagnostics=diags,
            errors=raw.get("errors", []),
            warnings=raw.get("warnings", []),
        )

    def execute(self, session: Any, parameters: dict[str, Any] | None = None) -> Any:
        """Executes this query against a Voyager Session or database bridge.

        Args:
            session: Voyager Session or database bridge instance.
            parameters: Optional additional runtime parameters.

        Returns:
            ExecutionResult containing rows, SQLAlchemy mappings/scalars access, and graph entity extraction.

        Example:
            # Requires a live database session; ``result.show()`` also needs a notebook/UI.
            >>> result = query.execute(session)  # doctest: +SKIP
            >>> rows = result.mappings().all()  # doctest: +SKIP
            >>> viewer = result.show()  # doctest: +SKIP
        """
        return session.execute(self, parameters=parameters)

    def show(self, session: Any | None = None, **kwargs: Any) -> Any:
        """Visualizes this query in an interactive notebook GraphViewer widget.

        Args:
            session: Optional Voyager Session or DatabaseBridge to execute against.
            **kwargs: Additional styling or layout options passed to GraphViewer.

        Returns:
            Interactive GraphViewer component.
        """
        from voyager_ogm.viewer import GraphViewer

        return GraphViewer.from_query(self, session=session, **kwargs)


class Path(Query):
    """Path pattern specification builder for graph topologies.

    Used to define independent path chains for multi-pattern MATCH clauses
    via ``Query.match_patterns(p1, p2)``.

    Example:
        >>> p1 = Path.match(u).to("KNOWS").node(f)
        >>> p2 = Path.match(u).to("WORKS_AT").node(c)
        >>> query = Query.match_patterns(p1, p2).where(c.country == "UK").return_(u.name, f.name)
    """

    pass


def explain(target: Query) -> Query:
    """Dry run plan explanation modifier.

    Returns an independent cloned query with execution mode set to explain
    (or explain_and_profile if already profiled).

    Args:
        target: The target Query instance to explain.

    Returns:
        A new Query instance with explain mode applied.

    Example:
        >>> explained = explain(query)
    """
    return target.clone().explain()


def profile(target: Query) -> Query:
    """Execution profiling modifier with real metrics.

    Returns an independent cloned query with execution mode set to profile
    (or explain_and_profile if already explained).

    Args:
        target: The target Query instance to profile.

    Returns:
        A new Query instance with profile mode applied.

    Example:
        >>> profiled = profile(query)
    """
    return target.clone().profile()


def validate_query(
    query: str, registry: Any = None, dialect: str | None = None
) -> ConformanceReport:
    """Validates a raw graph query string against the SchemaRegistry.

    Args:
        query: Query string in openCypher, ISO GQL, or SQL:2023 PGQ.
        registry: Optional SchemaRegistry instance. Defaults to the global registry.
        dialect: Optional dialect override (e.g. ``"cypher"``, ``"iso_gql"``,
            ``"sql_pgq"``, ``"age"``). When omitted, SQL/PGQ and AGE forms are
            inferred from the text and other queries use dialect-neutral rules
            that treat ``--`` as a line comment, so Cypher undirected patterns
            such as ``(a)--(b)`` require ``dialect="cypher"``.

    Returns:
        ConformanceReport containing is_valid, diagnostics, errors, and warnings.
    """
    from voyager_ogm._voyager_rs import validate_query_against_schema

    native_reg = getattr(registry, "_native", registry)
    raw = validate_query_against_schema(query, native_reg, dialect)
    diags = [
        ConformanceDiagnostic(
            severity=d["severity"],
            code=d["code"],
            message=d["message"],
            entity_id=d.get("entity_id"),
            suggestion=d.get("suggestion"),
        )
        for d in raw.get("diagnostics", [])
    ]
    return ConformanceReport(
        is_valid=raw.get("is_valid", True),
        diagnostics=diags,
        errors=raw.get("errors", []),
        warnings=raw.get("warnings", []),
    )


_QUERY_HIDDEN_COLUMNS: weakref.WeakKeyDictionary[Query, tuple[str, ...]] = (
    weakref.WeakKeyDictionary()
)
_QUERY_HIDDEN_LOCK = threading.RLock()


def _get_query_hidden_columns(query: object) -> tuple[str, ...]:
    with _QUERY_HIDDEN_LOCK:
        try:
            return _QUERY_HIDDEN_COLUMNS.get(cast(Query, query), ())
        except TypeError:
            return ()


def _set_query_hidden_columns(query: Query, columns: tuple[str, ...]) -> None:
    with _QUERY_HIDDEN_LOCK:
        if columns:
            _QUERY_HIDDEN_COLUMNS[query] = columns
        else:
            _QUERY_HIDDEN_COLUMNS.pop(query, None)


def _hidden_columns_for(query_or_statement: object) -> frozenset[str]:
    """Returns internal projection column names hidden from user surfaces."""
    cols = getattr(query_or_statement, "_hidden_columns", None)
    if cols:
        return frozenset(str(c) for c in cols)
    query_cols = _get_query_hidden_columns(query_or_statement)
    if not query_cols:
        return frozenset()
    return frozenset(str(c) for c in query_cols)


def _merge_union_hidden_columns(left: Query, right: Query) -> None:
    """Preserves hidden metadata on UNION only when every branch carries the exact same set."""
    left_hidden = _get_query_hidden_columns(left)
    if not left_hidden:
        return
    right_hidden = _get_query_hidden_columns(right)
    if frozenset(left_hidden) == frozenset(right_hidden):
        return
    _set_query_hidden_columns(left, ())


__all__ = [
    "ColumnMeta",
    "CompiledQuery",
    "ConformanceDiagnostic",
    "ConformanceReport",
    "FieldConstraintError",
    "Path",
    "Query",
    "SchemaValidationError",
    "explain",
    "hybridmethod",
    "profile",
    "validate_query",
]
