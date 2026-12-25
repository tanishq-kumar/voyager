"""Voyager OGM Rich Expression Engine.

Provides an AST expression tree builder in Python with comprehensive operator overloads,
arithmetic calculations, functions, conditional CASE WHEN expressions, and comprehensions.
"""

from __future__ import annotations

import datetime
import math
import threading
from collections import UserDict, UserList
from collections.abc import Callable, Mapping, Sequence
from functools import partial
from typing import TYPE_CHECKING, Any, Literal, Union, cast, overload

if TYPE_CHECKING:
    from voyager_ogm.types import Duration, Point

_native_module: Any
try:
    import voyager_ogm._voyager_rs as _native_module

    HAS_VOYAGER_RS = True
except ImportError:
    _native_module = None
    HAS_VOYAGER_RS = False

# The native extension is always importable in a built installation; these
# fallbacks keep the pure-Python expression tree importable for documentation
# tooling that does not have the compiled module.
AstExpr: Any = getattr(_native_module, "AstExpr", None)
VoyagerError: Any = getattr(_native_module, "VoyagerError", ValueError)


# Query Spec version facts come from the native extension so the Rust core is
# the single source of truth. The fallbacks keep documentation tooling that
# imports this module without a built extension working.
SPEC_VERSION: int = int(getattr(_native_module, "QUERY_SPEC_VERSION", 1))
SPEC_REVISION: int = int(getattr(_native_module, "QUERY_SPEC_REVISION", 1))

AGGREGATION_CONTEXT_MESSAGE = (
    "aggregations are only valid in WITH/RETURN projections; "
    "an AggregationExpr (for example p.id.count()) cannot be used inside "
    "where(), a binary or unary expression, a function argument, order_by, "
    "a set value, or another expression position"
)


def _reject_aggregation(value: Any) -> None:
    """Raises when an aggregation is placed in a non-projection expression."""
    if getattr(value, "_is_aggregation", False):
        raise VoyagerError(AGGREGATION_CONTEXT_MESSAGE, code="INVALID_CLAUSE")


def _validate_utf8_string(value: object, what: str) -> None:
    """Rejects a Python string with a lone UTF-16 surrogate using the shared Rust helper."""
    if not isinstance(value, str):
        return
    if HAS_VOYAGER_RS and AstExpr is not None:
        try:
            AstExpr.ident(value)
        except Exception as exc:
            if getattr(exc, "code", None) == "INVALID_INPUT":
                from voyager_ogm.errors import VoyagerInputValueError

                raise VoyagerInputValueError(
                    f"{what} contains a lone UTF-16 surrogate, which cannot be encoded as UTF-8"
                ) from None
        else:
            return
    try:
        value.encode("utf-8")
    except UnicodeEncodeError:
        from voyager_ogm.errors import VoyagerInputValueError

        raise VoyagerInputValueError(
            f"{what} contains a lone UTF-16 surrogate, which cannot be encoded as UTF-8"
        ) from None


def _validate_literal_strings(value: object, what: str) -> None:
    """Validates strings nested in a literal value for lone surrogates.

    Walks concrete ``dict``/``collections.UserDict`` (keys and values),
    ``list``/``tuple``/``collections.UserList`` and ``set``/``frozenset``
    containers and their subclasses iteratively so cyclic or deeply nested
    containers neither recurse nor are visited more than once. Other objects
    (including arbitrary ``collections.abc`` mappings, sequences and sets) are
    never iterated.
    """
    stack: list[tuple[object, str]] = [(value, what)]
    seen: set[int] = set()
    while stack:
        item, label = stack.pop()
        if isinstance(item, str):
            _validate_utf8_string(item, label)
        elif isinstance(item, (bytes, bytearray)):
            continue
        elif isinstance(item, (dict, UserDict)):
            container_id = id(item)
            if container_id in seen:
                continue
            seen.add(container_id)
            key_label = f"{label} key"
            for key, nested in item.items():
                stack.append((nested, label))
                stack.append((key, key_label))
        elif isinstance(item, (list, tuple, UserList)):
            container_id = id(item)
            if container_id in seen:
                continue
            seen.add(container_id)
            for nested in item:
                stack.append((nested, label))
        elif isinstance(item, (set, frozenset)):
            container_id = id(item)
            if container_id in seen:
                continue
            seen.add(container_id)
            for nested in item:
                stack.append((nested, label))


def _encode_spec_non_finite(value: Any) -> Any:
    """Recursively encodes non-finite floats as Query Spec sentinel objects."""
    if isinstance(value, float) and not math.isfinite(value):
        if math.isnan(value):
            token = "NaN"
        elif value < 0:
            token = "-Infinity"
        else:
            token = "Infinity"
        return {"$voyager_float": token}
    if isinstance(value, tuple):
        return tuple(_encode_spec_non_finite(item) for item in value)
    if isinstance(value, list):
        return [_encode_spec_non_finite(item) for item in value]
    if isinstance(value, dict):
        return {key: _encode_spec_non_finite(item) for key, item in value.items()}
    return value


_RESERVED_FLOAT_KEY_MESSAGE = (
    "Query Spec v1 reserves the literal map key `$voyager_float` for non-finite float "
    "sentinels; a literal map whose only key is `$voyager_float` cannot be exported; "
    "rename the key or add another key"
)

_spec_export_state = threading.local()


def _reject_reserved_float_key(value: Any) -> None:
    """Raises when an exported literal contains the reserved sole-key map shape."""
    if isinstance(value, dict) and len(value) == 1 and next(iter(value)) == "$voyager_float":
        from voyager_ogm.errors import VoyagerInputValueError

        raise VoyagerInputValueError(_RESERVED_FLOAT_KEY_MESSAGE)
    if isinstance(value, (list, tuple)):
        for item in value:
            _reject_reserved_float_key(item)
    elif isinstance(value, dict):
        for item in value.values():
            _reject_reserved_float_key(item)


def _map_value_expression(value: Any) -> _ExpressionBase:
    """Lowers one map value, keeping an aggregation as the function-call AST form.

    The AST has no separate aggregate node inside an expression: an aggregate in
    a map value is a plain function call, which is what a Query Spec document
    writes as ``["fn", name, [expression]]``. ``AggregationExpr`` is only a
    projection-item wrapper, so it is lowered to that same call here; the Rust
    implicit-grouping and nesting guards still run on the result.

    ``count_distinct`` and ``collect_distinct`` are refused because the
    map-value lowering has no way to spell the ``DISTINCT`` modifier; a plain
    ``fn.call("count_distinct", ...)`` or ``fn.call("collect_distinct", ...)``
    is not an ``AggregationExpr`` and is left to the compiler as before.
    """
    expression = to_expression(value)
    if not getattr(expression, "_is_aggregation", False):
        return expression
    aggregation = cast(AggregationExpr, expression)
    distinct_rewrites = {
        "count_distinct": "WITH count(DISTINCT x) AS n RETURN {n: n}",
        "collect_distinct": "WITH collect(DISTINCT x) AS xs RETURN {xs: xs}",
    }
    rewrite = distinct_rewrites.get(aggregation.func)
    if rewrite is not None:
        raise VoyagerError(
            f"DISTINCT aggregates cannot be map values yet: compute {aggregation.func} in a "
            "WITH clause and reference the projected alias, for example "
            f"`{rewrite}`",
            code="INVALID_CLAUSE",
        )
    if aggregation.expr is not None:
        argument = aggregation.expr
    elif aggregation.field_name in ("", "*"):
        # The legacy whole-variable form aggregates the variable itself, the
        # same way `_project_aggregation` lowers `aggregate(var, "*", ...)`.
        argument = IdentExpr(aggregation.target_alias)
    else:
        argument = PropExpr(
            aggregation.target_alias,
            aggregation.field_name,
            model_class=aggregation.model_class,
        )
    return FunctionExpr(aggregation.func, [argument])


class _ExpressionBase:
    """Shared base for Voyager OGM AST expressions and typed bound fields."""

    _native_expr: Any = None

    def to_spec(self) -> Any:
        """Converts this expression into an AST descriptor tuple recognized by the native Rust FFI engine."""
        raise NotImplementedError

    def to_spec_dict(self) -> dict[str, Any]:
        """Converts this expression into a versioned AST spec dictionary.

        Non-finite float literals are encoded as
        ``{"$voyager_float": "NaN" | "Infinity" | "-Infinity"}`` sentinel
        objects so the dictionary is strict JSON when dumped with
        ``allow_nan=False``. A literal map or expression map whose only key is
        the reserved ``$voyager_float`` key (including nested inside a list,
        map or expression) raises ``VoyagerInputValueError`` with code
        ``INVALID_INPUT``.
        """
        previous = getattr(_spec_export_state, "active", False)
        _spec_export_state.active = True
        try:
            spec = self.to_spec()
        finally:
            _spec_export_state.active = previous
        return {
            "spec_version": SPEC_VERSION,
            "spec_revision": SPEC_REVISION,
            "expr": _encode_spec_non_finite(spec),
        }

    def as_(self, alias: str) -> AliasedExpr:
        """Assigns a projection alias name to this expression in RETURN clauses."""
        return AliasedExpr(self, alias)

    def has_label(self, *labels: str) -> LabelPredicateExpr:
        """Constructs a label predicate on this identifier: `var:Label1:Label2`.

        Every listed label must be present on the bound node or relationship,
        matching the Cypher conjunction spelling `var:Label1:Label2`.
        """
        name = getattr(self, "name", None)
        if not isinstance(name, str) or not name:
            raise VoyagerError(
                "has_label() needs an identifier expression such as ident('i'); "
                "use has_label(variable, label) for a bare variable name",
                code="INVALID_CLAUSE",
            )
        return LabelPredicateExpr(name, labels)

    def __bool__(self) -> bool:
        """Explicitly disallows evaluating AST expressions in a boolean context."""
        raise TypeError(
            f"Evaluating a Voyager {type(self).__name__} in a boolean context (e.g. 'if expr:' or 'expr and expr') "
            "is not supported. Use query filters (e.g. Query.where(...)) or logical operators (&, |) instead."
        )

    # Arithmetic Operator Overloads
    def __add__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(self, "+", to_expression(other))

    def __radd__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(to_expression(other), "+", self)

    def __sub__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(self, "-", to_expression(other))

    def __rsub__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(to_expression(other), "-", self)

    def __mul__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(self, "*", to_expression(other))

    def __rmul__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(to_expression(other), "*", self)

    def __truediv__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(self, "/", to_expression(other))

    def __rtruediv__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(to_expression(other), "/", self)

    def __mod__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(self, "%", to_expression(other))

    def __rmod__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(to_expression(other), "%", self)

    def __neg__(self) -> UnaryExpr:
        return UnaryExpr("-", self)

    def concat(self, other: Any) -> BinaryExpr:
        """String concatenation operator (`||` in GQL/SQL, `+` in Cypher)."""
        return BinaryExpr(self, "||", to_expression(other))

    # Boolean & Bitwise Operator Overloads
    def __and__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(self, "AND", to_expression(other))

    def __rand__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(to_expression(other), "AND", self)

    def __or__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(self, "OR", to_expression(other))

    def __ror__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(to_expression(other), "OR", self)

    def __xor__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(self, "XOR", to_expression(other))

    def __rxor__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(to_expression(other), "XOR", self)

    def __invert__(self) -> UnaryExpr:
        return UnaryExpr("NOT", self)

    # Comparison Operator Overloads
    def __eq__(self, other: Any) -> BinaryExpr:  # type: ignore[override]  # ty: ignore[incompatible-method-override]
        return BinaryExpr(self, "=", to_expression(other))

    def __ne__(self, other: Any) -> BinaryExpr:  # type: ignore[override]  # ty: ignore[incompatible-method-override]
        return BinaryExpr(self, "!=", to_expression(other))

    def __lt__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(self, "<", to_expression(other))

    def __le__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(self, "<=", to_expression(other))

    def __gt__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(self, ">", to_expression(other))

    def __ge__(self, other: Any) -> BinaryExpr:
        return BinaryExpr(self, ">=", to_expression(other))

    # Extended Predicates
    def in_(self, other: Any) -> BinaryExpr:
        """Constructs an `IN` containment predicate expression."""
        if isinstance(other, (list, tuple, set)):
            return BinaryExpr(self, "IN", ListLiteralExpr([to_expression(x) for x in other]))
        return BinaryExpr(self, "IN", to_expression(other))

    def not_in(self, other: Any) -> BinaryExpr:
        """Constructs a `NOT IN` non-containment predicate expression."""
        if isinstance(other, (list, tuple, set)):
            return BinaryExpr(self, "NOT IN", ListLiteralExpr([to_expression(x) for x in other]))
        return BinaryExpr(self, "NOT IN", to_expression(other))

    def regex(self, pattern: Any) -> BinaryExpr:
        """Constructs a regular expression `=~` matching predicate expression."""
        return BinaryExpr(self, "=~", to_expression(pattern))

    def is_null(self) -> UnaryExpr:
        """Constructs an `IS NULL` unary predicate expression."""
        return UnaryExpr("IS NULL", self)

    def is_not_null(self) -> UnaryExpr:
        """Constructs an `IS NOT NULL` unary predicate expression."""
        return UnaryExpr("IS NOT NULL", self)

    def char_length(self) -> FunctionExpr:
        """Standard ISO GQL / SQL length function `char_length(expr)`."""
        from voyager_ogm.fn import char_length

        return char_length(self)

    def upper(self) -> FunctionExpr:
        """Standard uppercase conversion function `upper(expr)`."""
        from voyager_ogm.fn import upper

        return upper(self)

    def lower(self) -> FunctionExpr:
        """Standard lowercase conversion function `lower(expr)`."""
        from voyager_ogm.fn import lower

        return lower(self)

    def distance_to(self, other: Any) -> FunctionExpr:
        """Computes spatial distance expression `point.distance(self, other)`."""
        return FunctionExpr("point.distance", [self, to_expression(other)])

    # Aggregation Operators
    def count(self) -> AggregationExpr:
        """Returns a `COUNT(self)` aggregation expression."""
        return AggregationExpr(self, func="count")

    def count_distinct(self) -> AggregationExpr:
        """Returns a `COUNT(DISTINCT self)` aggregation expression."""
        return AggregationExpr(self, func="count_distinct")

    def sum(self) -> AggregationExpr:
        """Returns a `SUM(self)` aggregation expression."""
        return AggregationExpr(self, func="sum")

    def avg(self) -> AggregationExpr:
        """Returns an `AVG(self)` aggregation expression."""
        return AggregationExpr(self, func="avg")

    def min(self) -> AggregationExpr:
        """Returns a `MIN(self)` aggregation expression."""
        return AggregationExpr(self, func="min")

    def max(self) -> AggregationExpr:
        """Returns a `MAX(self)` aggregation expression."""
        return AggregationExpr(self, func="max")

    def collect(self) -> AggregationExpr:
        """Returns a `COLLECT(self)` aggregation expression."""
        return AggregationExpr(self, func="collect")

    def collect_distinct(self) -> AggregationExpr:
        """Returns a `COLLECT(DISTINCT self)` aggregation expression."""
        return AggregationExpr(self, func="collect_distinct")


class Expression(_ExpressionBase):
    """Base class for all Voyager OGM AST expressions."""

    def contains(self, substring: Any) -> BinaryExpr:
        """Constructs a string `CONTAINS` predicate expression."""
        return BinaryExpr(self, "CONTAINS", to_expression(substring))

    def startswith(self, prefix: Any) -> BinaryExpr:
        """Constructs a string `STARTS WITH` predicate expression."""
        return BinaryExpr(self, "STARTS WITH", to_expression(prefix))

    def endswith(self, suffix: Any) -> BinaryExpr:
        """Constructs a string `ENDS WITH` predicate expression."""
        return BinaryExpr(self, "ENDS WITH", to_expression(suffix))


AggregationFunction = Literal[
    "count",
    "count_distinct",
    "sum",
    "avg",
    "min",
    "max",
    "collect",
    "collect_distinct",
]

_AGGREGATION_FUNCTIONS: tuple[str, ...] = (
    "count",
    "count_distinct",
    "sum",
    "avg",
    "min",
    "max",
    "collect",
    "collect_distinct",
)


def _validated_aggregation_function(candidate: Any) -> AggregationFunction:
    """Returns a known aggregation function name or raises a coded error."""
    if candidate not in _AGGREGATION_FUNCTIONS:
        raise VoyagerError(
            f"Unknown aggregation function: {candidate}. Expected one of: "
            f"{', '.join(_AGGREGATION_FUNCTIONS)}.",
            code="INVALID_CLAUSE",
        )
    return cast(AggregationFunction, candidate)


class AggregationExpr(Expression):
    """Container for AST column aggregation expressions (e.g. COUNT, AVG).

    The legacy ``(target, field, func)`` spelling aggregates ``target.field``
    and requires ``func``. Passing an :class:`Expression` as the first argument
    aggregates that whole expression instead, so ``(p.age * 2).sum()`` compiles
    to ``SUM(p.age * 2)``; name that function positionally or as ``func=``, not
    both.
    """

    _is_aggregation = True

    @overload
    def __init__(
        self,
        target: _ExpressionBase,
        field: AggregationFunction | None = None,
        func: AggregationFunction | None = None,
        model_class: type | None = None,
    ) -> None: ...

    @overload
    def __init__(
        self,
        target: str,
        field: str | None = None,
        func: AggregationFunction | None = None,
        model_class: type | None = None,
    ) -> None: ...

    def __init__(
        self,
        target: str | _ExpressionBase,
        field: str | None = None,
        func: AggregationFunction | None = None,
        model_class: type | None = None,
    ) -> None:
        if isinstance(target, _ExpressionBase):
            if field is not None and func is not None:
                raise TypeError(
                    "AggregationExpr() accepts the aggregation function either "
                    "positionally or as func=, not both"
                )
            _reject_wildcard(target)
            self.expr: _ExpressionBase | None = target
            self.target = ""
            self.target_alias = ""
            self.field = ""
            self.field_name = ""
            # `AggregationExpr(expr, "sum")` and
            # `AggregationExpr(expr, func="sum")` both name the function.
            self.func = _validated_aggregation_function(
                func if func is not None else field or "count"
            )
        else:
            if func is None:
                raise TypeError(
                    "AggregationExpr() requires func for the legacy (target, field, func) form"
                )
            self.expr = None
            self.target = target
            self.target_alias = target
            self.field = field or ""
            self.field_name = field or ""
            self.func = _validated_aggregation_function(func)
        self.model_class = model_class

    def to_spec(
        self,
    ) -> tuple[str, object, str, None] | tuple[str, str, str, str, None]:
        """Converts this aggregation into an AST spec descriptor tuple."""
        _validate_utf8_string(self.target, "Aggregation target")
        _validate_utf8_string(self.field, "Aggregation property")
        _validate_utf8_string(self.func, "Aggregation function")
        if self.expr is not None:
            return ("agg", self.expr.to_spec(), self.func, None)
        return ("agg", self.target, self.field, self.func, None)

    def __repr__(self) -> str:
        if self.expr is not None:
            return f"{self.func.upper()}({self.expr!r})"
        tgt = self.target or (self.model_class.__name__ if self.model_class else "")
        if tgt:
            return f"{self.func.upper()}({tgt}.{self.field})"
        return f"{self.func.upper()}(.{self.field})"


class PropExpr(Expression):
    """Property expression accessing a property on an aliased node or edge variable: `var.prop`."""

    def __init__(
        self,
        target_alias: str,
        field_name: str,
        model_class: type | None = None,
    ) -> None:
        self.target_alias = target_alias
        self.field_name = field_name
        self.target = target_alias
        self.field = field_name
        self.model_class = model_class
        if HAS_VOYAGER_RS and AstExpr is not None:
            try:
                self._native_expr = AstExpr.prop(target_alias, field_name)
            except Exception:
                self._native_expr = None

    def to_spec(self) -> tuple[str, str, str]:
        """Converts this property access into an AST spec descriptor tuple."""
        _validate_utf8_string(self.target_alias, "Property target")
        _validate_utf8_string(self.field_name, "Property name")
        return ("prop", self.target_alias, self.field_name)

    def __repr__(self) -> str:
        return f"{self.target_alias}.{self.field_name}"


class IdentExpr(Expression):
    """Identifier expression referencing a variable directly: `var`."""

    def __init__(self, name: str) -> None:
        self.name = name
        if HAS_VOYAGER_RS and AstExpr is not None:
            try:
                self._native_expr = AstExpr.ident(name)
            except Exception:
                self._native_expr = None

    def to_spec(self) -> tuple[str, str]:
        """Converts this identifier into an AST spec descriptor tuple."""
        _validate_utf8_string(self.name, "Identifier")
        return ("ident", self.name)

    def project(
        self,
        *props: str,
        all_properties: bool = False,
        **computed: _MapValue,
    ) -> MapProjectionExpr:
        """Builds a map projection over this variable: ``target {.prop, .*, key: expr}``."""
        return MapProjectionExpr(self, props, all_properties, computed)

    def __repr__(self) -> str:
        return self.name


class WildcardExpr(_ExpressionBase):
    """Wildcard projection carrying every variable in scope: `WITH *` / `RETURN *`.

    Use the exported :data:`STAR` singleton in a WITH or RETURN projection
    position. A wildcard cannot be aliased, aggregated, or used as an ordinary
    expression.

    ``STAR`` is a singleton, so compare it with ``is``. Its ``__hash__`` is
    object identity, which lets it be a set/dict key without changing the
    expression semantics: like every Voyager expression, ``STAR == other``
    builds a ``BinaryExpr`` predicate instead of returning a bool.
    """

    __hash__ = object.__hash__

    def to_spec(self) -> tuple[str]:
        """Converts this wildcard into an AST spec descriptor tuple."""
        return ("wildcard",)

    def __repr__(self) -> str:
        return "*"


STAR = WildcardExpr()


WILDCARD_AS_EXPRESSION_MESSAGE = (
    "wildcard cannot be used as an expression or an aggregation argument; "
    "use STAR only as a WITH/RETURN projection item"
)


def _reject_wildcard(value: object) -> None:
    """Raises when the wildcard projection is placed inside an expression."""
    if isinstance(value, WildcardExpr):
        raise VoyagerError(WILDCARD_AS_EXPRESSION_MESSAGE, code="INVALID_CLAUSE")


class LabelPredicateExpr(Expression):
    """Label predicate on a bound node or relationship: `var:Label1:Label2`.

    Every listed label must be present, matching the Cypher conjunction meaning
    of `var:Label1:Label2`.
    """

    def __init__(self, variable: str, labels: Sequence[str]) -> None:
        if not isinstance(variable, str) or not variable:
            raise VoyagerError(
                "label predicate requires a non-empty variable name",
                code="INVALID_CLAUSE",
            )
        names = list(labels)
        if not names:
            raise VoyagerError(
                "label predicate requires at least one label name",
                code="INVALID_CLAUSE",
            )
        for name in names:
            if not isinstance(name, str) or not name:
                raise VoyagerError(
                    "label predicate label names must be non-empty strings",
                    code="INVALID_CLAUSE",
                )
        self.variable = variable
        self.labels = names
        if HAS_VOYAGER_RS and AstExpr is not None:
            try:
                self._native_expr = AstExpr.label(variable, names)
            except Exception:
                self._native_expr = None

    def to_spec(self) -> tuple[str, str, list[str]]:
        """Converts this label predicate into an AST spec descriptor tuple."""
        _validate_utf8_string(self.variable, "Label predicate variable")
        for label_name in self.labels:
            _validate_utf8_string(label_name, "Label predicate label")
        return ("label", self.variable, list(self.labels))

    def __repr__(self) -> str:
        return f"{self.variable}:{':'.join(self.labels)}"


class LabelExpr:
    """Typed boolean label or relationship-type expression.

    Use :func:`label` for a concrete name, :data:`ANY_LABEL` for the wildcard,
    and the ``|``, ``&`` and ``~`` operators to combine them. The result is
    accepted wherever :meth:`Query.node`, :meth:`Query.to`, :meth:`Query.from_`
    or :meth:`Query.edge` takes labels or relationship types.

    Instances are immutable and can only be created through :func:`label`,
    :data:`ANY_LABEL` and those operators; constructing one directly raises
    :class:`TypeError`.
    """

    __slots__ = ("_kind", "_label", "_children")

    _kind: Literal["label", "and", "or", "not", "wildcard"]
    _label: str | None
    _children: tuple[LabelExpr, ...]

    def __init__(
        self,
        kind: Literal["label", "and", "or", "not", "wildcard"],
        label_name: str | None = None,
        children: tuple[LabelExpr, ...] = (),
        *,
        _key: object,
    ) -> None:
        if _key is not _LABEL_EXPR_KEY:
            raise TypeError(
                "LabelExpr is immutable and must be created with label(), "
                "ANY_LABEL, or the |, & and ~ operators"
            )
        object.__setattr__(self, "_kind", kind)
        object.__setattr__(self, "_label", label_name)
        object.__setattr__(self, "_children", children)

    def __setattr__(self, name: str, value: object) -> None:
        raise AttributeError("LabelExpr is immutable")

    def __delattr__(self, name: str) -> None:
        raise AttributeError("LabelExpr is immutable")

    def __or__(self, other: LabelExpr) -> LabelExpr:
        if not isinstance(other, LabelExpr):
            raise TypeError("label expressions can only be combined with another LabelExpr")
        return LabelExpr("or", children=(self, other), _key=_LABEL_EXPR_KEY)

    def __and__(self, other: LabelExpr) -> LabelExpr:
        if not isinstance(other, LabelExpr):
            raise TypeError("label expressions can only be combined with another LabelExpr")
        return LabelExpr("and", children=(self, other), _key=_LABEL_EXPR_KEY)

    def __invert__(self) -> LabelExpr:
        return LabelExpr("not", children=(self,), _key=_LABEL_EXPR_KEY)

    def __bool__(self) -> bool:
        raise TypeError(
            "a Voyager LabelExpr cannot be evaluated as a boolean; pass it to Query.node() or Query.edge()"
        )

    def to_spec(self) -> dict[str, object]:
        """Returns the Query Spec ``LabelExpr`` object for this expression."""
        if self._kind == "label":
            _validate_utf8_string(self._label or "", "Label")
            return {"label": self._label if self._label is not None else ""}
        if self._kind == "wildcard":
            return {"wildcard": True}
        if self._kind == "not":
            return {"not": self._children[0].to_spec()}
        return {self._kind: [child.to_spec() for child in self._children]}

    def __repr__(self) -> str:
        if self._kind == "label":
            return f"label({self._label!r})"
        if self._kind == "wildcard":
            return "ANY_LABEL"
        if self._kind == "not":
            child = self._children[0]
            inner = f"({child!r})" if child._kind in ("and", "or") else repr(child)
            return f"~{inner}"
        if self._kind == "or":
            return " | ".join(repr(child) for child in self._children)
        return " & ".join(
            f"({child!r})" if child._kind == "or" else repr(child) for child in self._children
        )


_LABEL_EXPR_KEY = object()


def label(name: str) -> LabelExpr:
    """Creates a single label or relationship-type name for a :class:`LabelExpr`."""
    if not isinstance(name, str):
        raise TypeError("label() requires a string name")
    return LabelExpr("label", name, _key=_LABEL_EXPR_KEY)


ANY_LABEL: LabelExpr = LabelExpr("wildcard", _key=_LABEL_EXPR_KEY)


class ParamExpr(Expression):
    """Parameter reference expression: `$param`."""

    def __init__(self, name: str) -> None:
        self.name = name

    def to_spec(self) -> tuple[str, str]:
        """Converts this parameter reference into an AST spec descriptor tuple."""
        _validate_utf8_string(self.name, "Parameter")
        return ("param", self.name)

    def __repr__(self) -> str:
        return f"${self.name}"


def _iso_text_has_offset(iso: str) -> bool:
    """Returns whether an ISO time or date-time text carries a UTC offset.

    A `zoneinfo.ZoneInfo` on a bare `datetime.time` has a `tzinfo` but no date
    to resolve, so `isoformat()` emits no offset; that wall-clock value is a
    local time, matching what origin/main bound as a plain string.
    """
    if iso.endswith("Z"):
        return True
    time = iso.split("T", 1)[1] if "T" in iso else iso
    return len(time) > 8 and ("+" in time[8:] or "-" in time[8:])


def _format_timedelta_iso(value: datetime.timedelta) -> str:
    """Formats a timedelta exactly as Voyager's native save/bulk path writes it.

    The driver encoder is the single source of truth so a typed predicate binds
    the same text as the saved value on a plain-string engine (FalkorDB, Apache
    AGE); the ``Duration`` fallback keeps documentation tooling without the
    compiled extension working.
    """
    if HAS_VOYAGER_RS:
        return cast(
            "str",
            _native_module.format_timedelta_iso(value.days, value.seconds, value.microseconds),
        )
    from voyager_ogm.types import Duration

    return Duration.from_timedelta(value).to_iso()


class LiteralExpr(Expression):
    """Literal scalar or list value: `42`, `'Alice'`, `True`, `null`.

    Standard Python temporal values and Voyager's rich Duration/Point types are
    converted to their typed literal descriptors so the native Rust emitter can
    choose the constructor each dialect supports.
    """

    def __init__(self, value: Any) -> None:
        self.value = value
        self._typed_spec: tuple[str, Any] | None = None
        typed_native: Callable[[], Any] | None = None
        has_native = HAS_VOYAGER_RS and AstExpr is not None

        def native_literal(name: str, *args: Any) -> Callable[[], Any] | None:
            if not has_native:
                return None
            return partial(getattr(AstExpr, name), *args)

        if isinstance(value, datetime.datetime):
            iso = value.isoformat()
            if _iso_text_has_offset(iso):
                self._typed_spec = ("lit_datetime", iso)
                typed_native = native_literal("lit_datetime", iso)
            else:
                self._typed_spec = ("lit_localdatetime", iso)
                typed_native = native_literal("lit_localdatetime", iso)
        elif isinstance(value, datetime.date):
            iso = value.isoformat()
            self._typed_spec = ("lit_date", iso)
            typed_native = native_literal("lit_date", iso)
        elif isinstance(value, datetime.time):
            iso = value.isoformat()
            if _iso_text_has_offset(iso):
                self._typed_spec = ("lit_time", iso)
                typed_native = native_literal("lit_time", iso)
            else:
                self._typed_spec = ("lit_localtime", iso)
                typed_native = native_literal("lit_localtime", iso)
        elif isinstance(value, datetime.timedelta):
            iso = _format_timedelta_iso(value)
            self._typed_spec = ("lit_duration", iso)
            typed_native = native_literal("lit_duration", iso)
        else:
            from voyager_ogm.types import Duration, Point

            if isinstance(value, Duration):
                iso = value.to_iso()
                self._typed_spec = ("lit_duration", iso)
                typed_native = native_literal("lit_duration", iso)
            elif isinstance(value, Point):
                self._typed_spec = value.to_spec()

                def point_native(point: Point = value) -> Any:
                    return point._native_expr

                typed_native = point_native if has_native else None
        if has_native:
            if typed_native is not None:
                # A typed literal is validated by the native builder; an invalid
                # value must surface as its coded VoyagerError instead of being
                # swallowed and retried as a plain spec literal.
                self._native_expr = typed_native()
            else:
                try:
                    self._native_expr = AstExpr.literal(value)
                except Exception:
                    self._native_expr = None

    def to_spec(self) -> tuple[str, Any]:
        """Converts this literal value into an AST spec descriptor tuple.

        During query construction this returns the raw Python value, including
        non-finite floats and ordinary maps whose only key happens to be
        ``$voyager_float``. Only when called inside :meth:`to_spec_dict` (an
        export context) is a literal map whose only key is the reserved
        ``$voyager_float`` key refused with ``INVALID_INPUT``; the sentinel
        encoding itself is applied by :meth:`_ExpressionBase.to_spec_dict` and
        the native exporters.
        """
        if self._typed_spec is not None:
            return self._typed_spec
        _validate_literal_strings(self.value, "Literal string")
        if HAS_VOYAGER_RS and AstExpr is not None and self._native_expr is None:
            try:
                AstExpr.literal(self.value)
            except Exception as exc:
                if getattr(exc, "code", None) == "INVALID_INPUT":
                    raise
        if getattr(_spec_export_state, "active", False):
            _reject_reserved_float_key(self.value)
        return ("lit", self.value)

    def __repr__(self) -> str:
        return repr(self.value)


class ListLiteralExpr(Expression):
    """List literal of expression items: `[expr1, expr2, ...]`."""

    def __init__(self, items: Sequence[_ExpressionBase]) -> None:
        for item in items:
            _reject_aggregation(item)
            _reject_wildcard(item)
        self.items = list(items)

    def to_spec(self) -> tuple[str, list[Any]]:
        """Converts this list literal into an AST spec descriptor tuple."""
        return ("list", [item.to_spec() for item in self.items])

    def __repr__(self) -> str:
        return f"[{', '.join(repr(i) for i in self.items)}]"


_MapValue = Union[
    _ExpressionBase,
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
    "Duration",
    "Point",
]


class MapLiteralExpr(Expression):
    """Map literal of expression values: `{key1: expr1, key2: expr2}`."""

    def __init__(self, entries: Mapping[str, _MapValue]) -> None:
        if not isinstance(entries, Mapping):
            raise VoyagerError(
                "map_() requires a mapping of keys to values",
                code="INVALID_CLAUSE",
            )
        self.entries: list[tuple[str, _ExpressionBase]] = []
        seen: set[str] = set()
        for key, value in entries.items():
            if not isinstance(key, str):
                raise VoyagerError(
                    "map literal keys must be strings",
                    code="INVALID_CLAUSE",
                )
            if key in seen:
                raise VoyagerError(
                    f"Invalid map literal: duplicate key {key!r}",
                    code="INVALID_CLAUSE",
                )
            seen.add(key)
            expression = _map_value_expression(value)
            _reject_wildcard(expression)
            self.entries.append((key, expression))

    def to_spec(self) -> tuple[str, list[tuple[str, object]]]:
        """Converts this map literal into an AST spec descriptor tuple.

        In an export context (:meth:`to_spec_dict`), a map expression whose only
        key is the reserved ``$voyager_float`` key is refused with the same
        ``INVALID_INPUT`` error as a literal map; query construction returns
        the raw entries.
        """
        for key, _value in self.entries:
            _validate_utf8_string(key, "Map key")
        if (
            getattr(_spec_export_state, "active", False)
            and len(self.entries) == 1
            and self.entries[0][0] == "$voyager_float"
        ):
            from voyager_ogm.errors import VoyagerInputValueError

            raise VoyagerInputValueError(_RESERVED_FLOAT_KEY_MESSAGE)
        return ("map", [(key, value.to_spec()) for key, value in self.entries])

    def __repr__(self) -> str:
        return "{" + ", ".join(f"{k!r}: {v!r}" for k, v in self.entries) + "}"


class MapProjectionExpr(Expression):
    """Map projection over a bound value: `target {.prop, .*, key: expr}`."""

    def __init__(
        self,
        target: _ExpressionBase | object,
        props: Sequence[str],
        all_properties: bool,
        computed: Mapping[str, _MapValue],
    ) -> None:
        self.target = _projection_target(target)
        self.props: list[str] = []
        seen: set[str] = set()
        for prop in props:
            if not isinstance(prop, str):
                raise VoyagerError(
                    "map projection property names must be strings",
                    code="INVALID_CLAUSE",
                )
            if prop in seen:
                raise VoyagerError(
                    f"Invalid map projection: duplicate output key {prop!r}",
                    code="INVALID_CLAUSE",
                )
            seen.add(prop)
            self.props.append(prop)
        if not isinstance(all_properties, bool):
            raise VoyagerError(
                "Invalid map projection: 'all_properties' is a reserved keyword and must be a bool; rename the computed entry",
                code="INVALID_CLAUSE",
            )
        self.all_properties = all_properties
        self.computed: list[tuple[str, _ExpressionBase]] = []
        for key, value in computed.items():
            if key in seen:
                raise VoyagerError(
                    f"Invalid map projection: duplicate output key {key!r}",
                    code="INVALID_CLAUSE",
                )
            seen.add(key)
            expression = _map_value_expression(value)
            _reject_wildcard(expression)
            self.computed.append((key, expression))
        if not self.props and not self.all_properties and not self.computed:
            raise VoyagerError(
                "Invalid map projection: at least one selector or entry is required",
                code="INVALID_CLAUSE",
            )

    def to_spec(self) -> tuple[str, object, list[object]]:
        """Converts this map projection into an AST spec descriptor tuple."""
        for prop in self.props:
            _validate_utf8_string(prop, "Map projection property")
        for key, _value in self.computed:
            _validate_utf8_string(key, "Map projection key")
        elements: list[object] = [("prop", prop) for prop in self.props]
        if self.all_properties:
            elements.append(("all",))
        elements.extend(("entry", key, value.to_spec()) for key, value in self.computed)
        return ("map_proj", self.target.to_spec(), elements)

    def __repr__(self) -> str:
        parts = [f".{prop}" for prop in self.props]
        if self.all_properties:
            parts.append(".*")
        parts.extend(f"{key}: {value!r}" for key, value in self.computed)
        return f"{self.target!r} {{{', '.join(parts)}}}"


def _projection_target(target: _ExpressionBase | object) -> _ExpressionBase:
    """Resolves a projection target to a variable identifier expression."""
    if isinstance(target, IdentExpr):
        return target
    if isinstance(target, _ExpressionBase):
        raise VoyagerError(
            "Invalid map projection target: a map projection must target a bound variable "
            "(a node, a relationship, or a WITH/UNWIND-bound value); use an identifier "
            "such as col('p') instead of a property, literal or other expression",
            code="INVALID_CLAUSE",
        )
    to_spec = getattr(target, "to_spec", None)
    if callable(to_spec):
        expression = to_spec()
        if isinstance(expression, IdentExpr):
            return expression
    alias = getattr(target, "_alias", None)
    if isinstance(alias, str) and alias:
        return IdentExpr(alias)
    alias = getattr(target, "alias", None)
    if isinstance(alias, str) and alias:
        return IdentExpr(alias)
    raise VoyagerError(
        "map projection target must be a bound variable alias",
        code="INVALID_CLAUSE",
    )


def map_(entries: Mapping[str, _MapValue]) -> MapLiteralExpr:
    """Creates an explicit map literal expression from a mapping.

    A raw Python ``dict`` in an expression position keeps its historical
    meaning as a nested Query Spec document. Use this factory (or an
    object-wrapped spec with an ``expr`` key) when a Cypher map value is
    intended. Keys follow the same identifier rule as property names (a
    Unicode letter or ``_`` followed by letters, digits and ``_``); a
    non-mapping argument raises ``VoyagerError`` with code ``INVALID_CLAUSE``.
    Values may be expressions, lists, maps and aggregation expressions such as
    ``p.count()`` or ``p.name.sum()``. A ``count_distinct`` or
    ``collect_distinct`` aggregation (``p.name.count_distinct()``,
    ``p.name.collect_distinct()`` or ``fn.collect_distinct(...)``) raises
    ``VoyagerError`` with code ``INVALID_CLAUSE`` and the rewrite ``WITH
    count(DISTINCT x) AS n RETURN {n: n}`` or ``WITH collect(DISTINCT x) AS xs
    RETURN {xs: xs}``; a plain ``fn.call("count_distinct", ...)`` or
    ``fn.call("collect_distinct", ...)`` is not an ``AggregationExpr`` and is
    not refused here.
    """
    return MapLiteralExpr(entries)


class BinaryExpr(Expression):
    """Binary expression connecting two expressions with an operator: `left OP right`."""

    def __init__(self, left: _ExpressionBase, op: str, right: _ExpressionBase) -> None:
        _reject_aggregation(left)
        _reject_aggregation(right)
        self.left = left
        self.op = op
        self.right = right

        # Backward compatibility attributes for PredicateExpr
        if isinstance(left, PropExpr):
            self.target = left.target_alias
            self.field = left.field_name
            self.value = getattr(right, "value", right)

        if HAS_VOYAGER_RS and AstExpr is not None:
            try:
                l_nat = getattr(left, "_native_expr", None)
                if l_nat is None:
                    l_nat = left.to_spec()
                r_nat = getattr(right, "_native_expr", None)
                if r_nat is None:
                    r_nat = right.to_spec()
                op_norm = op.lower().replace(" ", "_")
                self._native_expr = AstExpr.binary(l_nat, op_norm, r_nat)
            except Exception:
                self._native_expr = None

    def to_spec(self) -> tuple[str, str, Any, Any]:
        """Converts this binary expression into an AST spec descriptor tuple."""
        _validate_utf8_string(self.op, "Binary operator")
        op_norm = self.op.lower().replace(" ", "_")
        return ("bin", op_norm, self.left.to_spec(), self.right.to_spec())

    def __repr__(self) -> str:
        return f"({self.left!r} {self.op} {self.right!r})"


class UnaryExpr(Expression):
    """Unary prefix or postfix expression: `NOT expr`, `-expr`, `expr IS NULL`."""

    def __init__(self, op: str, operand: _ExpressionBase) -> None:
        _reject_aggregation(operand)
        self.op = op
        self.operand = operand
        if HAS_VOYAGER_RS and AstExpr is not None:
            try:
                op_nat = getattr(operand, "_native_expr", None)
                if op_nat is None:
                    op_nat = operand.to_spec()
                self._native_expr = AstExpr.unary(op, op_nat)
            except Exception:
                self._native_expr = None

    def to_spec(self) -> tuple[str, str, Any]:
        """Converts this unary expression into an AST spec descriptor tuple."""
        _validate_utf8_string(self.op, "Unary operator")
        return ("unary", self.op, self.operand.to_spec())

    def __repr__(self) -> str:
        if self.op.upper() in ("IS NULL", "IS NOT NULL"):
            return f"({self.operand!r} {self.op})"
        return f"({self.op} {self.operand!r})"


class FunctionExpr(Expression):
    """Function invocation expression: `func(arg1, arg2, ...)`."""

    def __init__(self, name: str, args: Sequence[_ExpressionBase]) -> None:
        for arg in args:
            _reject_aggregation(arg)
            _reject_wildcard(arg)
        self.name = name
        self.args = list(args)
        if HAS_VOYAGER_RS and AstExpr is not None:
            try:
                arg_nats = []
                for a in self.args:
                    nat = getattr(a, "_native_expr", None)
                    arg_nats.append(a.to_spec() if nat is None else nat)
                self._native_expr = AstExpr.function(name, arg_nats)
            except Exception:
                self._native_expr = None

    def to_spec(self) -> tuple[str, str, list[Any]]:
        """Converts this function invocation into an AST spec descriptor tuple."""
        _validate_utf8_string(self.name, "Function name")
        return ("fn", self.name, [a.to_spec() for a in self.args])

    def __repr__(self) -> str:
        args_str = ", ".join(repr(a) for a in self.args)
        return f"{self.name}({args_str})"


class CaseExpr(Expression):
    """CASE WHEN conditional branching expression."""

    def __init__(
        self,
        operand: _ExpressionBase | None,
        branches: Sequence[tuple[_ExpressionBase, _ExpressionBase]],
        else_expr: _ExpressionBase | None = None,
    ) -> None:
        _reject_aggregation(operand)
        for when, then in branches:
            _reject_aggregation(when)
            _reject_aggregation(then)
        _reject_aggregation(else_expr)
        self.operand = operand
        self.branches = list(branches)
        self.else_expr = else_expr

    def to_spec(self) -> tuple[str, Any, list[tuple[Any, Any]], Any]:
        """Converts this CASE WHEN expression into an AST spec descriptor tuple."""
        operand_spec = self.operand.to_spec() if self.operand is not None else None
        branches_spec = [(w.to_spec(), t.to_spec()) for w, t in self.branches]
        else_spec = self.else_expr.to_spec() if self.else_expr is not None else None
        return ("case", operand_spec, branches_spec, else_spec)

    def __repr__(self) -> str:
        op_str = f" {self.operand!r}" if self.operand is not None else ""
        branches_str = " ".join(f"WHEN {w!r} THEN {t!r}" for w, t in self.branches)
        else_str = f" ELSE {self.else_expr!r}" if self.else_expr is not None else ""
        return f"CASE{op_str} {branches_str}{else_str} END"


class CaseBuilder:
    """Fluent builder for constructing `CASE WHEN` conditional expressions."""

    def __init__(self, operand: Any | None = None) -> None:
        self._operand = to_expression(operand) if operand is not None else None
        self._branches: list[tuple[_ExpressionBase, _ExpressionBase]] = []
        self._else: _ExpressionBase | None = None

    def when(self, condition: Any, result: Any) -> CaseBuilder:
        """Adds a `WHEN condition THEN result` branch."""
        self._branches.append((to_expression(condition), to_expression(result)))
        return self

    def else_(self, result: Any) -> CaseExpr:
        """Adds the fallback `ELSE result` branch and finishes the CASE expression."""
        self._else = to_expression(result)
        return self.end()

    def end(self) -> CaseExpr:
        """Finishes the CASE expression without an ELSE branch."""
        return CaseExpr(self._operand, self._branches, self._else)


class ListCompExpr(Expression):
    """List comprehension expression: `[x IN list WHERE cond | map_expr]`."""

    def __init__(
        self,
        var: str,
        list_expr: Expression,
        where: Expression | None = None,
        map_expr: Expression | None = None,
    ) -> None:
        _reject_aggregation(list_expr)
        _reject_aggregation(where)
        _reject_aggregation(map_expr)
        self.var = var
        self.list_expr = list_expr
        self.where = where
        self.map_expr = map_expr

    def to_spec(self) -> tuple[str, str, Any, Any, Any]:
        """Converts this list comprehension into an AST spec descriptor tuple."""
        _validate_utf8_string(self.var, "List comprehension variable")
        where_spec = self.where.to_spec() if self.where is not None else None
        map_spec = self.map_expr.to_spec() if self.map_expr is not None else None
        return ("list_comp", self.var, self.list_expr.to_spec(), where_spec, map_spec)

    def __repr__(self) -> str:
        wh_str = f" WHERE {self.where!r}" if self.where is not None else ""
        map_str = f" | {self.map_expr!r}" if self.map_expr is not None else ""
        return f"[{self.var} IN {self.list_expr!r}{wh_str}{map_str}]"


class PatternCompExpr(Expression):
    """Pattern comprehension expression: `[(pattern) WHERE cond | proj]`."""

    def __init__(
        self,
        path: Any,
        proj: Expression,
        where: Expression | None = None,
    ) -> None:
        _reject_aggregation(proj)
        _reject_aggregation(where)
        self.path = path
        self.proj = proj
        self.where = where

    def to_spec(self) -> tuple[str, Any, Any, Any]:
        """Converts this pattern comprehension into an AST spec descriptor tuple."""
        to_native = getattr(self.path, "_to_native_builder", None)
        if callable(to_native):
            path_spec = to_native()
        elif hasattr(self.path, "to_spec"):
            path_spec = self.path.to_spec()
        else:
            path_spec = self.path
        _validate_literal_strings(path_spec, "Pattern comprehension path")
        where_spec = self.where.to_spec() if self.where is not None else None
        return ("pattern_comp", path_spec, where_spec, self.proj.to_spec())

    def __repr__(self) -> str:
        wh_str = f" WHERE {self.where!r}" if self.where is not None else ""
        return f"[({self.path!r}){wh_str} | {self.proj!r}]"


def _has_mutations(target: Any) -> bool:
    """Checks whether a target query or AST container contains mutating clauses."""
    if hasattr(target, "has_mutations") and callable(target.has_mutations):
        return bool(target.has_mutations())
    if (
        hasattr(target, "_native")
        and hasattr(target._native, "has_mutations")
        and callable(target._native.has_mutations)
    ):
        return bool(target._native.has_mutations())
    return False


class SubqueryExpr(Expression):
    """Existential or Scalar count subquery expression: `EXISTS { MATCH ... }` or `COUNT { MATCH ... }`."""

    def __init__(self, kind: str, subquery: Any) -> None:
        if _has_mutations(subquery):
            raise ValueError("Subqueries do not support mutating clauses (CREATE/MERGE/SET/DELETE)")
        self.kind = kind
        self.subquery = subquery

    def to_spec(self) -> tuple[str, Any]:
        """Converts this subquery into an AST spec descriptor tuple."""
        _validate_utf8_string(self.kind, "Subquery kind")
        if _has_mutations(self.subquery):
            raise ValueError("Subqueries do not support mutating clauses (CREATE/MERGE/SET/DELETE)")
        to_native = getattr(self.subquery, "_to_native_builder", None)
        if callable(to_native):
            sub_spec = to_native()
        elif hasattr(self.subquery, "to_spec"):
            sub_spec = self.subquery.to_spec()
        else:
            sub_spec = self.subquery
        _validate_literal_strings(sub_spec, "Subquery")
        return (self.kind, sub_spec)

    def __repr__(self) -> str:
        return f"{self.kind.upper()} {{ {self.subquery!r} }}"


class AliasedExpr(Expression):
    """Expression with a projection alias: `expr AS alias`."""

    def __init__(self, expr: _ExpressionBase, alias: str) -> None:
        self.expr = expr
        self.alias = alias

    def to_spec(self) -> tuple[str, Any, str]:
        """Converts the inner aliased expression into an AST spec descriptor tuple."""
        _validate_utf8_string(self.alias, "Alias")
        return ("alias", self.expr.to_spec(), self.alias)

    def __repr__(self) -> str:
        return f"{self.expr!r} AS {self.alias}"


def to_expression(val: Any) -> Expression:
    """Coerces any Python object into a Voyager OGM AST `Expression`."""
    _reject_wildcard(val)
    if isinstance(val, Expression):
        return val
    if hasattr(val, "_alias"):
        return IdentExpr(val._alias)
    if hasattr(val, "target_alias") and hasattr(val, "field_name"):
        return PropExpr(
            str(val.target_alias),
            str(val.field_name),
            model_class=getattr(val, "model_class", None),
        )
    if hasattr(val, "alias") and isinstance(val.alias, str):
        return IdentExpr(val.alias)
    if hasattr(val, "name") and not hasattr(val, "alias"):
        return PropExpr(
            "",
            str(val.name or ""),
            model_class=getattr(val, "_owner", None),
        )
    return LiteralExpr(val)


def ident(name: str) -> IdentExpr:
    """Creates an identifier expression."""
    return IdentExpr(name)


def wildcard() -> WildcardExpr:
    """Returns the wildcard projection `*` (same object as :data:`STAR`)."""
    return STAR


def has_label(variable: str | IdentExpr, *labels: str) -> LabelPredicateExpr:
    """Creates a label predicate `variable:Label1:Label2` for a bound variable.

    Every listed label must be present, matching the Cypher conjunction meaning
    of `variable:Label1:Label2`.
    """
    name = variable.name if isinstance(variable, IdentExpr) else variable
    return LabelPredicateExpr(name, labels)


def col(name: str) -> IdentExpr:
    """Creates a column identifier expression."""
    return IdentExpr(name)


def prop(var: str, prop_name: str) -> PropExpr:
    """Creates a property access expression `var.prop`."""
    return PropExpr(var, prop_name)


def param(name: str) -> ParamExpr:
    """Creates a parameter reference expression `$name`."""
    return ParamExpr(name.lstrip("$"))


def lit(val: Any) -> LiteralExpr:
    """Creates a literal value expression."""
    return LiteralExpr(val)


def list_comprehension(
    var: str | IdentExpr,
    list_expr: Any,
    where: Any = None,
    map_expr: Any = None,
) -> ListCompExpr:
    """Creates a list comprehension expression `[x IN list WHERE cond | map_expr]`."""
    var_name = var.name if isinstance(var, IdentExpr) else str(var)
    wh = to_expression(where) if where is not None else None
    mp = to_expression(map_expr) if map_expr is not None else None
    return ListCompExpr(var_name, to_expression(list_expr), wh, mp)


def pattern_comprehension(
    path: Any,
    proj: Any,
    where: Any = None,
) -> PatternCompExpr:
    """Creates a pattern comprehension expression `[(pattern) WHERE cond | proj]`."""
    wh = to_expression(where) if where is not None else None
    return PatternCompExpr(path, to_expression(proj), wh)


def case(operand: Any | None = None) -> CaseBuilder:
    """Creates a fluent `CASE WHEN` expression builder."""
    return CaseBuilder(operand)
