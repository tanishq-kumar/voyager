# Voyager OGM Query Spec Interchange Protocol (v1)

## Overview

The **Query Spec Interchange Protocol** is the canonical, language-agnostic Abstract Syntax Tree (AST) exchange contract for Voyager OGM. It defines how graph queries, traversal chains, filter predicates, DML mutations, aggregations, and pagination are serialized across FFI boundaries between:

- Python SDK (`voyager-ogm`)
- TypeScript / Node.js SDK (`@voyager-ogm/client`)
- Native Rust Core Engine (`voyager-ogm` / `voyager-pyo3`)
- AI Model Context Protocol (MCP) servers and language agents

This formal ABI contract guarantees cross-language stability and deterministic translation into target dialects (**openCypher**, **ISO/IEC 39075:2024 GQL**, **SQL:2023 PGQ**, and **Apache AGE**).

---

## 1. Specification Versioning (`spec_version` and `spec_revision`)

Every query spec document **must** carry a top-level integer attribute:
```json
{
  "spec_version": 1
}
```

Documents may also carry an optional integer `spec_revision` (minimum `1`):

```json
{
  "spec_version": 1,
  "spec_revision": 1
}
```

`spec_version` is required only at the document root. Nested specs — each
`matches[i]` and `with_clauses[i]` object, a nested spec passed to `exists` or
`count`, and an object-wrapped expression — may omit it. If a nested object does
declare it, it must be `1`; any other value is rejected at that nested
`spec_version` key.

`spec_revision` is optional everywhere, root and nested alike, and JSON `null`
means the same as omitting it. A missing revision is revision `1`, today's v1
format. The consumer rejects a value below `1`, a non-integer value, and a
value above the revision it supports, at the containing object's
`/spec_revision` pointer.

### Compatibility and versioning

Query Spec uses **major + revision** versioning:

- **Major** (`spec_version`) changes only for a break: anything that would
  change how an existing valid v1 document compiles moves to `spec_version: 2`.
- **Revision** (`spec_revision`) increments for every backwards-compatible
  addition to v1: a new optional key, a new optional tag or enum value, or a
  new optional position in an existing shape. A document that does not use the
  addition compiles exactly as before.
- **Consumers report the revision they support.** This build accepts
  `spec_version: 1` up to revision `1`. The Rust crate exports
  `voyager_ogm::spec::SPEC_VERSION` and `voyager_ogm::spec::SPEC_REVISION`;
  Python exposes `QUERY_SPEC_VERSION` and `QUERY_SPEC_REVISION` from
  `voyager_ogm._voyager_rs` (the old `voyager_ogm.QUERY_SPEC_VERSION` and
  `voyager_ogm.QUERY_SPEC_REVISION` root imports still work through the 0.6.x
  deprecation shim), and `voyager doctor` prints `query spec: v1 revision 1`.
- **Newer documents are rejected, never guessed.** A document whose
  `spec_revision` is newer than the consumer supports fails with
  `INVALID_SPEC` at `/spec_revision` and a message like
  `The query spec requires Query Spec revision 2; this Voyager supports up to
  revision 1.` An older consumer therefore refuses a document instead of
  silently dropping a construct it does not understand.
- **The guarantee takes effect with Voyager 1.0.0.** Until then (0.x releases),
  v1 may still change in breaking ways and is listed as **Breaking** in
  `CHANGELOG.md`. Before 0.9.0, vector expectations may change without a
  `SPEC_REVISION` bump; from 0.9.0, each breaking change bumps the revision
  (the alternative spellings removed in this revision are an example).
- **`Query.to_spec_dict()` exports the query before optimisation.** It
  serialises the fluent query as built, not the optimised AST, so
  `compile(..., optimize=True)` may emit a different statement.
- **To bump the revision**, change `SPEC_REVISION` in
  `crates/voyager-ogm/src/spec/mod.rs`, update `x-spec-revision` and the
  `spec_revision` descriptions in `spec/query_spec.v1.schema.json`, add or
  update the reference vectors under `spec/vectors/`, and add a `CHANGELOG.md`
  entry. The schema `$id` stays
  `https://voyager-ogm.org/schemas/query-spec/v1.json` for every v1 revision;
  the `x-spec-revision` annotation and the description identify the revision,
  so existing v1 links keep resolving while the revision stays visible.

### Compatibility Rules
1. **Major Version Invariance**: The native Rust compiler (`compile_query_from_spec`) and internal builders strictly reject unknown major versions:
   - Any payload missing a root `"spec_version"` is rejected immediately with:
     `Missing required 'spec_version' in query spec dictionary. Expected 'spec_version': 1.`
   - Any payload with an unsupported version (`spec_version: 2`) is rejected with:
     `Unsupported query spec_version: 2. Supported major versions: 1.`
2. **Clause Versioning**: A nested clause or expression object (`matches[i]`, `with_clauses[i]`, an `exists`/`count` subquery spec and an object-wrapped expression) may optionally declare `"spec_version": 1` and `"spec_revision"`. If present, unknown versions are rejected at that nested key, and a newer revision is rejected at that nested `/spec_revision`.

---

## Errors

Every structural failure in the Query Spec v1 consumer raises `VoyagerError`
(a `ValueError` subclass) with:

- `code == "INVALID_SPEC"`.
- `path` set to a JSON Pointer to the offending element.
- the same pointer in the message, prefixed with `Invalid query spec at`.

The document root is the empty pointer `""`. Object members append `/name` and
array items append `/index`, so `/matches/0/paths/1/2` is the third step of the
second path of the first match. JSON Pointer escaping applies (`~` becomes
`~0`, `/` becomes `~1`).

Messages name JSON types (`string`, `number`, `boolean`, `null`, `array`,
`object`), not Python class names, because spec authors write JSON. An
expression-position rejection also names the explicit spelling to use:
`["lit", value]` for a scalar and `["lit", [...]]` / `["list", [...]]` for a
list.

Examples:

| Spec | `path` |
| :--- | :--- |
| `{"spec_version": 1, "bogus": 1}` | `/bogus` |
| `{"spec_version": 1}` (empty spec) | `""` |
| `{"matches": []}` (missing `spec_version`) | `/spec_version` |
| `{"spec_version": 1, "matches": 42}` | `/matches` |
| `{"spec_version": 1, "matches": [{"paths": [[["node","n",["N"],"extra"]]]}]}` (non-object node properties) | `/matches/0/paths/0/0/3` |
| `{"spec_version": 1, "matches": [{"paths": [[["node","n",["N"],{"name":"x"}]]]}]}` (bare scalar property value) | `/matches/0/paths/0/0/3/name` |
| `{"spec_version": 1, "matches": [{"paths": [[["node","n",["N"]],["edge","outgoing",["E"],null,null,null,{},1]]]}]}` (8th edge item) | `/matches/0/paths/0/1/7` |
| `{"spec_version": 1, "skip": -1, ...}` | `/skip` |

### `null` means omitted

At every optional key and optional array position, JSON `null` means the same as
omitting the key. This covers root `spec_revision`, `load_csv`, `projections`,
`distinct`, `order_by`, `skip`, `limit`, `pipeline`, `union`, `union_all`,
`call` and
`execution_mode`; match
`spec_revision`, `optional`, `path_mode`, `path_variable` and `where`;
with-clause `spec_revision`, `distinct`, `where`, `order_by`, `skip` and
`limit`; a procedure call's `arguments` and `yield`; a `call_subquery` item's `import`, `in_transactions` and `batch_size`; a pipeline `return`
clause's `distinct`, `order_by`, `skip` and `limit`;
the optional node and edge path-step items; and
the nullable expression positions (`case` operand and else branch, `list_comp`
where and map expressions, and `pattern_comp` where). Required keys do not accept
`null`: root `spec_version`, `matches[i].paths`, `with_clauses[i].projections`,
a pipeline `return` clause's `projections`, and the `expr` key of an
object-wrapped expression.

### Pagination values

`skip` and `limit` accept either a non-negative integral JSON number
or a parameter reference `["param", name]`, at the document root and inside a
`with_clauses[i]` object. The parameter name follows the same rule as every
other `param` expression: one leading `$` is stripped, and an empty name is
rejected.

```json
{
  "spec_version": 1,
  "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
  "projections": [["field", "p", "name", null]],
  "order_by": [["p", "name", true]],
  "skip": ["param", "s"],
  "limit": ["param", "l"]
}
```

Compiles on: `cypher`, `cypher_25`, `falkordb`, `iso_gql`, `age`, `sql_pgq`, `duck_pgq`.

This compiles to `MATCH (p:Person) RETURN p.name AS ... ORDER BY p.name ASC
SKIP $s LIMIT $l` in openCypher and Apache AGE, to `OFFSET $s LIMIT $l` in ISO
GQL, and to `LIMIT $l OFFSET $s` in SQL:PGQ. The parameter remains a parameter
in the compiled statement; bind `s` and `l` when the statement executes. A
bound value must be a non-negative integer. The Python execution path checks
this before dispatch, because Apache AGE, PostgreSQL and DuckDB otherwise
truncate a fractional value instead of raising.

The fluent API accepts the same form through `param()`:

```python
q = Query.match(p).return_(p.name).skip(param("s")).limit(param("l"))
```

`Query.to_spec_dict()` serialises those values back as `["param", "s"]` and
`["param", "l"]`, so the fluent query and its spec compile identically.

The following are rejected:

- Unknown object keys at the root, in a match clause, in a with clause, in a
  procedure call, and in an object-wrapped expression. The key sets are closed.
- Wrong container types for `load_csv`, `unwinds`, `matches`, `paths`,
  `mutations`, `with_clauses`, `projections`, `order_by`, `linear_clauses`, a
  procedure call's `arguments` and `yield`, and merge set lists.
- Unknown or wrongly spelled enum values. `path_mode` (`trail`, `simple`,
  `acyclic`, `walk`, `none`), `execution_mode` (`normal`, `explain`, `profile`,
  `explain_and_profile`), edge `direction` (`outgoing`, `incoming`,
  `undirected`), pipeline item keys, and aggregation function names (`count`,
  `count_distinct`, `sum`, `avg`, `min`, `max`, `collect`, `collect_distinct`)
  are exact and case-sensitive. The
  former direction aliases `out`/`->` (for `outgoing`), `in`/`<-` (for
  `incoming`) and `both`/`-`/`--` (for `undirected`) are rejected; the error
  names the canonical spelling. So are the mutation, path-step, projection and
  `linear_clauses` tags.
- The undocumented tag aliases `literal` (for `lit`) and `func` / `call` (for
  `fn`). They are rejected as unknown expression tags; write the canonical `lit`
  and `fn` tags.
- Boolean, negative or non-integral `skip` / `limit` literals. An
  integral JSON number such as `0.0` or `3.0` is accepted (the schema's
  `integer` type accepts it). Root `offset` is rejected at `/offset` with a
  message that names `skip`; it is not an alias. A malformed parameter array,
  such as `["param"]` or `["param", 7]`, is rejected at its own JSON Pointer.
- Negative `min_hops` / `max_hops` values. `min_hops` has minimum 0; `max_hops`
  has minimum 0 or may be `"unbounded"` for open upper bounds. When
  `max_hops` is `null`, the traversal is exactly `min_hops` hops. When
  `min_hops` is omitted or `null` and `max_hops` is set, the lower bound is 1.
- A bare or untagged array in an expression position: an empty array, a non-string
  first element (for example `[1, 2, 3]`) or an unknown first string (for
  example `["propp", ...]` or `["red", "green"]`). Every expression array must
  be tagged (see [Expression arrays are always tagged](#expression-arrays-are-always-tagged)).
- An `agg` array in an expression position. `agg` is a projection item only;
  the error at the array's path says aggregations are only valid as projection
  items instead of suggesting a literal spelling (see
  [Aggregations are projection items only](#aggregations-are-projection-items-only)).
- A path step `properties` item that is neither an object nor `null`, a
  non-null item past a step's documented shape (5th node item, 8th edge item),
  or a property value that is not a tagged expression.
- A `where` array whose first element is a scalar other than a string (for
  example `[1, 2, 3]`), which is neither one expression nor an array of
  expressions (see [`where`: one expression or a list](#where-one-expression-or-a-list-of-expressions)).
- An **empty spec**: a document that has none of `call`, `load_csv`, `unwinds`,
  `matches`, `mutations`, `with_clauses`, `projections`, or `linear_clauses`
  with content. `{"spec_version": 1}` and `{"spec_version": 1, "matches": []}`
  are both empty. Pagination and `execution_mode` alone do not make a spec
  non-empty.
- Root `distinct`, `order_by`, `skip` or `limit` without a non-empty
  root `projections` list. These belong to the final `RETURN`: without one they
  would be dropped, or (when `with_clauses` are present) fold into the last
  `WITH`, silently changing the query. The error is at the first offending key,
  for example `/limit`, and names `projections` in the message. A `union` or
  `union_all` root is the exception: its `order_by`/`skip`/`limit` apply to the
  combined result, so they are valid without root `projections`.
- A spec whose emitted statement would end in `WITH`: `with_clauses` without
  root `projections` and without mutations. Error at `/projections` ("a query
  ending in WITH needs root projections"). Mutations emit after `WITH`, so a
  spec that ends in a mutation is still valid.
- A `with_clauses[i].projections: []` empty list (error at
  `/with_clauses/i/projections`) and a `matches[i].paths: []` empty list (error
  at `/matches/i/paths`). Both would otherwise drop or misattach their
  `where`/pagination.
- A variable reference the fixed emission order cannot honour, such as a linear
  filter reading an alias a later `WITH` defines, or a mutation after a `WITH`
  targeting a variable that clause dropped. The error is at the identifier's own
  pointer and names the variable (see
  [Clause order and scope](#5-clause-order-and-scope)).
- A `WITH` projection that is not a bare variable and has no alias, such as
  `["field", "p", "name", null]` or `["agg", "p", "age", "count", null]`. The
  error is at the projection item's pointer (see
  [Clause order and scope](#5-clause-order-and-scope)).
- Any item past a fixed-arity shape (see the shapes below): `load_csv`,
  `unwinds` entries, every mutation tag, every projection tag, `order_by`
  entries, `linear_clauses` entries, merge `ON CREATE SET` / `ON MATCH SET`
  entries, `case` branches, and every expression tag. The error is at the extra
  item's own path, for example `/projections/0/4`. Path steps keep their
  separate documented trailing-`null` tolerance.
- A non-string `alias` name in `["alias", expression, name]`.
- An empty variable in `["prop", "", property]`, and an empty name in
  `["ident", ""]` or `["param", ""]`. A label predicate with an empty variable,
  an empty `labels` array, or an empty label name is rejected the same way.
- A JSON object in an expression position that has no `expr` key. Only the
  `exists`, `count` and `pattern_comp` payloads accept a nested query spec or
  path spec; every other object must be written as `{"expr": ...}` (the nested
  `spec_version` key is optional).
- A compile-time build or emission failure. These raise `VoyagerError` too:
  `INVALID_SPEC` at the document root (`path == ""`) when the AST cannot be
  built or emitted, or `UNSUPPORTED_FEATURE` / `UNSUPPORTED_DIALECT` when the
  core error identifies a dialect limitation. Messages name the AST node kind
  only, never a Rust debug dump.

Parameter names may be written with or without one leading `$`: `["param",
"$name"]` and `["param", "name"]` both bind `$name`, and an `unwinds` entry
`["$batch", "row"]` compiles to `UNWIND $batch AS row`, matching the Python
SDK's `param()`. Exactly one `$` is stripped. An `["alias", expression, name]`
expression is accepted only inside a projection: an `expr` projection uses the
name when its own alias is `null`, and the `alias` expression inside a
projection item is the same as carrying that name. In every other expression
position (`where`, `set`, function arguments, `order_by`, and so on) the alias
wrapper is rejected with `INVALID_SPEC` at the wrapper's own pointer; write the
inner expression directly instead.

`INVALID_CLAUSE` remains the code for non-spec callers, such as the fluent
Python/Rust builder API.

---

## 2. Root Query Spec Structure

```json
{
  "spec_version": 1,
  "load_csv": ["https://data.example.com/nodes.csv", true, "row"],
  "unwinds": [["$batch", "item"]],
  "matches": [
    {
      "spec_version": 1,
      "optional": false,
      "path_mode": "trail",
      "path_variable": "p",
      "paths": [
        [
          ["node", "u", ["User"], {"city": ["lit", "Berlin"]}],
          ["edge", "outgoing", ["KNOWS"], "r", 1, 2, {"since": ["lit", 2020]}],
          ["node", "f", ["User"]]
        ]
      ],
      "where": [
        ["bin", "gt", ["prop", "f", "age"], ["lit", 21]]
      ]
    }
  ],
  "with_clauses": [
    {
      "spec_version": 1,
      "distinct": false,
      "projections": [
        ["field", "u", "name", "user_name"],
        ["agg", "f", "id", "count", "friend_count"]
      ],
      "where": [
        ["bin", "gte", ["ident", "friend_count"], ["lit", 5]]
      ],
      "order_by": [
        [["ident", "friend_count"], false]
      ],
      "limit": 10
    }
  ],
  "projections": [
    ["expr", ["ident", "user_name"], null],
    ["expr", ["ident", "friend_count"], "total"]
  ],
  "distinct": false,
  "order_by": [
    [["ident", "user_name"], true]
  ],
  "skip": 0,
  "limit": 50,
  "execution_mode": "normal"
}
```

Compiles on: `cypher`, `cypher_25`, `falkordb`. `LOAD CSV` is not supported on ISO GQL, Apache AGE, SQL:PGQ or DuckPGQ.

### ORDER BY entries

`order_by` appears at the root and inside each `with_clauses[i]`. Every entry is one of two shapes:

| Shape | Description |
| :--- | :--- |
| `[variable, property, direction]` | Sort by a property of a bound variable, e.g. `["p", "name", true]`. |
| `[expression, direction]` | Sort by an expression descriptor, e.g. `[["fn", "size", [["prop", "p", "name"]]], "DESC"]`. |

`direction` accepts both a boolean and a string: `true` means ascending, `false` means descending, and the strings `"ASC"` / `"DESC"` are exact, uppercase spellings of the same two directions. A boolean and its string counterpart compile to the same statement, so `["p", "name", true]` and `["p", "name", "ASC"]` are equivalent. Any other value (for example `"asc"`, `"up"` or `1`) is rejected with an `INVALID_SPEC` error at the direction element (for example `/order_by/0/2`).

The `[variable, property, direction]` form reads `variable.property`, so it only
works for a variable bound by a pattern. To sort by a `WITH`/`RETURN` alias, use
the expression form with an identifier:
`[["ident", "friend_count"], false]`. Writing `["friend_count",
"friend_count", false]` compiles to `ORDER BY friend_count.friend_count`, which
is not the alias.

---

## 3. Path Step Tuples

Paths within `matches[i].paths` or `create`/`merge` mutations are sequences of steps:

| Step Type | Shape | Description |
| :--- | :--- | :--- |
| **Node** | `["node", variable, labels, properties]` | Node pattern, e.g. `["node", "u", ["User", "Admin"]]`. `variable` can be `null` for anonymous nodes. `properties` is optional: an object mapping property names to [expressions](#4-expression-ast-descriptors), for example `{"name": ["lit", "Alice"]}`. Omitted, `null`, and `{}` all mean no properties; any other non-object is rejected. |
| **Edge** | `["edge", dir, types, variable, min_hops, max_hops, properties]` | Directed or undirected relationship traversal. `dir` accepts exactly `"outgoing"`, `"incoming"`, and `"undirected"`; the spelling is case-sensitive, and the former aliases (`"out"`, `"->"`, `"in"`, `"<-"`, `"both"`, `"-"`, `"--"`) are rejected with an error naming the canonical form. `min_hops` has minimum 0. `max_hops` has minimum 0, or accepts `"unbounded"` to represent an unbounded upper bound (e.g. `*2..` in Cypher, `{2,}` in ISO GQL/PGQ). `max_hops: null` means exactly `min_hops` hops; when `min_hops` is omitted or `null` and `max_hops` is set, the lower bound is 1 (e.g. `*1..3` in Cypher, `{1,3}` in ISO GQL/PGQ). `variable`, `min_hops`, `max_hops` and `properties` may be omitted (`["edge", dir, types]`) and default to `null`. `properties` follows the same rules as the node step. A non-null item after `properties` is rejected. |

Property values follow the same strict rule as every other expression
position: each value must be a tagged expression such as `["lit", "Alice"]` or
`["param", "email"]`. A bare JSON scalar is rejected, for example
`{"name": "Alice"}` fails at `/matches/0/paths/0/0/3/name` with the
`["lit", value]` hint. Inline properties compile to the equivalent pattern in
openCypher, Apache AGE and ISO GQL; SQL:PGQ renders the same values as
`WHERE` predicates inside its node/edge pattern (for example
`(p IS Person WHERE p.name = $__v0)`).

### Label expressions

The `labels` position of a node step and the `types` position of an edge step
accept either the legacy `string[]` or a typed `LabelExpr` object. The legacy
form keeps its meaning: a node array is a conjunction (`["Person",
"Employee"]` compiles to `:Person:Employee`) and an edge array is a
disjunction (`["KNOWS", "LIKES"]` compiles to `:KNOWS|LIKES`). An empty array
means no label or type constraint, exactly as before. The typed object form has
exactly one key:

| Shape | Meaning |
| :--- | :--- |
| `{"label": "Person"}` | One concrete label or relationship type. |
| `{"and": [expr, expr, ...]}` | Conjunction; at least two sub-expressions. |
| `{"or": [expr, expr, ...]}` | Disjunction; at least two sub-expressions. |
| `{"not": expr}` | Negation of one sub-expression. |
| `{"wildcard": true}` | The explicit `%` wildcard, which matches any label or relationship type. For a node, `%` excludes a node with no label, whereas an empty legacy array adds no constraint at all; on a relationship both accept every type. |

```json
{
  "spec_version": 1,
  "matches": [
    {
      "paths": [[
        ["node", "n", {"and": [
          {"or": [{"label": "Person"}, {"label": "Company"}]},
          {"not": {"label": "Inactive"}}
        ]}],
        ["edge", "outgoing", {"or": [{"label": "KNOWS"}, {"label": "LIKES"}]}, "r"],
        ["node", "m", ["Person"]]
      ]]
    }
  ],
  "projections": [["field", "n", "name", null]]
}
```

Compiles on: `cypher`, `cypher_25`, `iso_gql`.

Every concrete name inside every nested expression follows the same identifier
rule as a label, relationship type, property or alias: a Unicode letter or `_`
followed by Unicode letters, digits and `_`. A name that fails the rule is
`INVALID_SPEC` at the exact nested pointer (for example
`/matches/0/paths/0/0/2/and/1/label`), so no part of an expression can carry
statement syntax. Malformed objects are rejected at their own pointer: multiple
keys at the labels/type object, an unknown key at that key, an `and`/`or` with
fewer than two items at that operator, a non-object `not` payload at `not`, and
a non-`true` `wildcard` at `wildcard`.

`spec_export` still emits the legacy array whenever the value is a simple node
conjunction or edge disjunction, so every existing document keeps its exact
shape. It emits the object form only when the array cannot express the value.
Engine support differs, and unsupported forms are compile-time
`UNSUPPORTED_FEATURE` rather than text an engine rejects:

- `cypher` and `cypher_25` (Neo4j 5.26 and 2026.04) support every form on both
  nodes and relationships. Memgraph shares the `cypher` dialect: its nodes
  accept every form, but its relationships accept only a single type or a plain
  `|` alternation; edge negation, conjunction, grouping and wildcard are a
  documented Memgraph runtime gap because the dialect cannot distinguish the
  engines.
- `falkordb` nodes accept only a colon-separated conjunction; relationships
  accept only a single type or a plain `|` alternation. Every other form raises
  `UNSUPPORTED_FEATURE` naming the dialect and operator.
- `age` accepts only one label and one relationship type per pattern, so any
  multiple-label, alternative-type or boolean expression raises
  `UNSUPPORTED_FEATURE`.
- `sql_pgq` accepts one label/type or a plain `|` disjunction on each end
  (`IS "A" | "B"`). Conjunction, negation, grouping and wildcard raise
  `UNSUPPORTED_FEATURE`.
- `duck_pgq` accepts only one label/type per pattern. Unlike PostgreSQL SQL/PGQ
  it rejects `IS "A" | "B"` with a parser error, so a disjunction raises
  `UNSUPPORTED_FEATURE`.
- `iso_gql` emits every form and is compile-only in this build.

---

## 4. Expression AST Descriptors

Expression trees used in `where`, `set`, and projections support fine-grained operators:

| Operator | Tuple / Array Shape | Description |
| :--- | :--- | :--- |
| **Property Access** | `["prop", var, property]` | Access entity property: `u.age` |
| **Identifier** | `["ident", name]` | Variable or alias identifier: `friend_count` |
| **Label Predicate** | `["label", var, labels]` | Node or relationship label test: `i:TextNode`. `labels` is a non-empty array of strings; every label must be present, so several labels mean all of them, like Cypher `i:A:B`. `var` is a variable reference and must be in scope. |
| **Parameter** | `["param", name]` | Query parameter reference: `$param` |
| **Literal** | `["lit", value]` | Any JSON value: a scalar (`42`, `"Alice"`, `true`, `null`), a list or an object. Non-finite floats are encoded as the sentinel object `{"$voyager_float": "NaN"}`, `{"$voyager_float": "Infinity"}` or `{"$voyager_float": "-Infinity"}`, which the consumer decodes back to the float; the sole-key map shape with key `$voyager_float` is therefore reserved. Exporting a literal map whose only key is `$voyager_float` fails with `INVALID_INPUT` whatever the value is (even a value other than the three sentinel strings), including nested inside a list or map. A map with any other sole key (for example `$voyager_floatx`), or a map that has `$voyager_float` plus another key, is an ordinary map. This sentinel encoding and export refusal apply only to Query Spec documents and expression/query export (`Query.to_spec()`/`to_spec_dict()`/`to_json()`, `Expression.to_spec_dict()`); building and compiling a fluent query keeps the raw Python values, so compiled statements and parameters are unchanged. |
| **Date** | `["lit_date", "YYYY-MM-DD"]` | Typed ISO-8601 calendar date with exactly four year digits. Cypher (Neo4j, Memgraph) emits `date($p)`; SQL/PGQ casts a date parameter; ISO GQL emits `CAST($p AS DATE)`; FalkorDB and Apache AGE bind the ISO string as a plain parameter. |
| **Zoned DateTime** | `["lit_datetime", "YYYY-MM-DDTHH:MM:SS[.fff](Z\|+HH:MM\|+HH:MM:SS\|-HH:MM)"]` | Typed zoned date-time. Cypher (Neo4j, Memgraph) emits `datetime($p)` and normalises a seconds-component offset or one beyond +/-18:00 to the same instant in UTC; SQL/PGQ casts to `TIMESTAMPTZ` (an offset beyond +/-15:59 or with a seconds component is normalised to the same instant in UTC); ISO GQL emits `CAST($p AS ZONED DATETIME)` and normalises the same offsets as Cypher; FalkorDB and Apache AGE bind the ISO string as a plain parameter. Memgraph shares `cypher` and has no zoned `time()` function, but `datetime()` works. |
| **Local DateTime** | `["lit_localdatetime", "YYYY-MM-DDTHH:MM:SS[.fff]"]` | Typed date-time without an offset. Cypher (Neo4j, Memgraph) emits `localdatetime($p)`; SQL/PGQ casts to `TIMESTAMP`; ISO GQL emits `CAST($p AS LOCAL DATETIME)`; FalkorDB and Apache AGE bind the ISO string as a plain parameter. |
| **Zoned Time** | `["lit_time", "HH:MM:SS[.fff](Z\|+HH:MM\|+HH:MM:SS\|-HH:MM)"]` | Typed zoned time. Cypher (Neo4j, Memgraph) emits `time($p)`; a seconds-component offset or one beyond +/-18:00 raises `INVALID_CLAUSE` there; SQL/PGQ casts to `TIMETZ`, which requires a whole-minute offset in +/-15:59 or the value is `INVALID_CLAUSE`; ISO GQL emits `CAST($p AS ZONED TIME)` and uses the Cypher offset limits; FalkorDB and Apache AGE bind the ISO string as a plain parameter. Memgraph has no `time()` function: with engine target `memgraph` (CLI `--engine memgraph`, `Query.compile(engine="memgraph")`, or a Memgraph session) it raises `UNSUPPORTED_FEATURE` naming Memgraph and `zoned time` at compile time, while engine-less `cypher` still emits `time($p)` and fails at runtime there. Query Spec has no engine field. |
| **Local Time** | `["lit_localtime", "HH:MM:SS[.fff]"]` | Typed local time. Cypher (Neo4j, Memgraph) emits `localtime($p)`; SQL/PGQ casts to `TIME`; ISO GQL emits `CAST($p AS LOCAL TIME)`; FalkorDB and Apache AGE bind the ISO string as a plain parameter. Memgraph accepts only `HH:MM:SS`, exactly 3 fractional digits, or exactly 6 fractional digits: with engine target `memgraph` any other emitted fractional length raises `UNSUPPORTED_FEATURE` naming Memgraph and `time literal` at compile time, while engine-less `cypher` still emits `localtime($p)` and fails at runtime there. |
| **Duration** | `["lit_duration", "P1Y2M3DT4H5M6S"]` | Typed ISO-8601 duration. A value may use a leading sign (`-P1DT2H`) or per-component signs (`P1M-2D`, `P1MT-1S`, `P-1M2D`). Cypher (Neo4j, Memgraph) emits `duration($p)` and rewrites a leading sign to per-component signs (`P-1DT-2H`, `PT-2H`, `PT-1.5S`), which Memgraph and FalkorDB accept inside `duration()`; Neo4j accepts both spellings. SQL/PGQ and DuckPGQ cast to `INTERVAL` and receive the equivalent SQL interval text (`1 months -2 days`, `-1 days -2 hours`); ISO GQL emits `CAST($p AS DURATION)` with the per-component spelling; FalkorDB and Apache AGE bind the original ISO string as a plain parameter. Memgraph accepts only an optional day component and ordered hour/minute/second components: with engine target `memgraph` the exact emitted duration text is checked against that allowlist, so a year, month or week component (including zero-digit spellings such as `P0Y2D`, `P0M3D`, `P0Y0M1D` or `P-0M2D`, and `P1W`), a fractional day combined with a time part (`P1.5DT2H`, `P0.5DT1.5H`, `P0.0DT1H`, `P-0.0DT1H`), or a fraction on a non-final time component (`PT1.5H30M`, `PT1.5M30S`) raises `UNSUPPORTED_FEATURE` naming Memgraph and `duration literal` at compile time; an all-zero spelling the emitter rewrites to `PT0S` (`P0Y`, `P0M`, `P0W`), fractional day alone (`P1.5D`), fractional time with an integer day (`P1DT0.5H`), and accepted day/time shapes stay allowed, while engine-less `cypher` still emits the same `duration($p)` text and fails at runtime there. A `lit_duration` on FalkorDB is bound and returned as a string; an engine-native duration such as `fn.duration(...)` keeps calendar months like the official client, so `P1M` returns `Duration(months=1)` and `P1M2D` returns `Duration(months=1, days=2)`, while negative values follow the official `relativedelta(timestamp, epoch)` decomposition. |
| **Point** | `["lit_point", [srid, x, y]]` / `["lit_point", [srid, x, y, z]]` | Typed spatial point. `srid` is one of `4326`/`7203` (2D) or `4979`/`9157` (3D); WGS-84 coordinates must be finite and inside the latitude/longitude bounds. Cypher emits `point($p)`; FalkorDB only accepts WGS-84 2D; SQL/PGQ, DuckPGQ, Apache AGE and ISO GQL reject it. The `fn.point(...)` function form is not dialect-guarded. |
| **Binary Op** | `["bin", op, left, right]` | Binary operators (canonical lowercase spellings; the consumer also accepts the uppercase word spellings): `eq` (`=`), `neq` (`!=`, `ne`, `<>`), `gt` (`>`), `gte` (`>=`, `ge`), `lt` (`<`), `lte` (`<=`, `le`), `and` (`&`), `or` (`\|`), `xor` (`^`), `add` (`+`), `sub` (`-`), `mul` (`*`), `div` (`/`), `mod` (`%`), `concat` (`\|\|`), `contains`, `starts_with` (`startswith`), `ends_with` (`endswith`), `regex` (`=~`), `in`, `not_in` (`not in`). Any other operator is `INVALID_SPEC` at the operator element. |
| **Unary Op** | `["unary", op, operand]` | `not` (`~`), unary minus as `["unary", "-", operand]` (the operator `neg` is an alias for `-`), `is_null` (`is null`), `is_not_null` (`is not null`). Negation has no top-level `neg` or `negate` tag. |
| **Function** | `["fn", name, [args...]]` | Function call: `["fn", "toUpper", [["prop", "u", "name"]]]` |
| **CASE WHEN** | `["case", operand, [[when, then]...], else]` | Conditional branching |
| **List Literal** | `["list", [items...]]` | Literal list of expressions |
| **Map Literal** | `["map", [[key, expr], ...]]` | Explicit map of expression values. Keys follow the same identifier rule as property names: a Unicode letter or `_` followed by Unicode letters, digits and `_`, so a key never contains statement syntax; keys must be unique. An empty `["map", []]` is valid. Exporting a fluent expression map whose only key is `$voyager_float` (including nested inside another expression) through `Expression.to_spec_dict()` is refused with the same `INVALID_INPUT` error and message as the reserved literal map, while a Query Spec document rejects the `$` key as `INVALID_SPEC` under the identifier rule; `map_({"$voyager_float": ...})` still constructs as an expression and its `to_spec()` stays raw. Cypher-family engines emit `{key: expr}` (an Apache AGE reserved-word key is backtick-quoted like the equivalent property name), ISO GQL emits `RECORD { "key": expr }` with a delimited field name, PostgreSQL SQL/PGQ emits `jsonb_build_object('key', ...)` and DuckPGQ emits `json_object('key', ...)`. A map that mixes an aggregate with a non-aggregated value (an implicit grouping key) is `UNSUPPORTED_FEATURE` on `cypher` (Neo4j and Memgraph), `cypher_25`, `falkordb`, `age` and `iso_gql`; compute the grouping values in a `WITH` first. A map whose values are only aggregates, constants and parameters compiles on every dialect (ISO GQL is compile-only), and a list-comprehension variable used inside the comprehension is locally bound and is not a grouping key. With no matching rows, `{c: count(p), k: 1}` returns one row `{c: 0, k: 1}` on Neo4j, FalkorDB and Apache AGE but no row on Memgraph, which treats a constant, parameter or locally-bound comprehension value next to an aggregate as a grouping key; SQL/PGQ and DuckPGQ also return no row because they group by that value. They group by the plain entries, cast a scalar literal value by its kind, and bind a list or map literal value as JSON text cast to the JSON type so `[]` stays a JSON array and `{}` an object; a null map-projection target on Apache AGE yields `{}` where Neo4j, Memgraph and FalkorDB yield `null`. |
| **Map Projection** | `["map_proj", target, [element, ...]]` | Map projection over a bound variable. `target` must be a variable identifier (`["ident", name]`, a node, a relationship, or a WITH/UNWIND-bound value); any other expression is `INVALID_SPEC` at the target pointer (`/…/1`). `elements` is non-empty and each element is one of `["prop", name]` (`.name`), `["entry", key, expr]` (`key: expr`) or `["all"]` (`.*`); output keys and `.*` may not repeat. Cypher-family engines emit `target {.name, .*, key: expr}`; ISO GQL rejects it with `UNSUPPORTED_FEATURE`; SQL/PGQ and DuckPGQ emit a JSON object constructor and reject `["all"]` with `UNSUPPORTED_FEATURE`. The aggregate rule and the Apache AGE null-target difference from Map Literal apply. |
| **Subquery Exists**| `["exists", subquery_spec]` | Existential graph subquery |
| **Subquery Count** | `["count", subquery_spec]` | Scalar subquery count |
| **Subquery Collect** | `["collect_subquery", query_spec]` | List-collecting subquery `COLLECT { ... }`. The payload is a complete query spec object that must return exactly one column and must not contain a mutation; the outer query's variables are visible inside, so the body may correlate on a bound name. `RETURN *` is not allowed in the body because the output name would not be statically known. `cypher` (Neo4j and Memgraph) and `cypher_25` emit the Cypher form; `falkordb`, `iso_gql`, `age`, `sql_pgq` and `duck_pgq` return `UNSUPPORTED_FEATURE`. |
| **Alias** | `["alias", inner, alias_name]` | Projection aliasing (only meaningful in projections) |

The recursive payload positions are fully typed:

- A `case` branch is exactly `[when, then]`; the `case` operand and else branch
  are an expression or `null`.
- `list_comp` is `["list_comp", variable, list_expr, where | null, map | null]`.
- `pattern_comp` is `["pattern_comp", path, where | null, projection]`, where
  `path` is a path-step list (the same shape as a `matches[i].paths` entry).
- An `exists` or `count` payload is either a nested query spec object (the same
  shape as the root document, with `spec_version` optional) or a path-step list.
- A `collect_subquery` payload is a complete query spec object (not a path-step
  list); a non-object is `INVALID_SPEC` at `/.../1`.
- `["lit", value]` accepts any JSON value. Non-finite floating-point values (`NaN`, `Infinity`, `-Infinity`) are written as the one-key sentinel object `{"$voyager_float": "NaN"}`, `{"$voyager_float": "Infinity"}` or `{"$voyager_float": "-Infinity"}` and decoded back to the float by the consumer. Because that shape is reserved, exporting a literal map whose sole key is `$voyager_float` is refused with `INVALID_INPUT` naming the key whatever the value is (even a value other than the three sentinel strings), including nested inside a list or map; a map with any other sole key (for example `$voyager_floatx`), or with `$voyager_float` plus another key, stays an ordinary map. The sentinel encoding and refusal are export/document rules only: fluent query construction and compilation still pass raw values, so compiled statements and parameters are unchanged.
- `["map", entries]` is an explicit expression map, not a nested query spec. A JSON
  object in an expression position keeps its object-wrapped-expression meaning
  (`{"expr": ...}`); a bare object that is not a valid nested spec is
  `INVALID_SPEC`, and its message names the `["map", ...]` tag. A key outside
  the identifier rule (a space, quote, backtick, backslash, `%`, `$`, control
  character, or an empty key) is `INVALID_SPEC` at the key's JSON Pointer.
  Exporting a fluent expression map whose only key is `$voyager_float` through
  `Expression.to_spec_dict()` (including nested inside another expression) is
  refused with the same `INVALID_INPUT` error and message as the reserved
  literal map; construction and `to_spec()` stay raw.
- `["map_proj", target, elements]` follows the same duplicate-output rule as the
  fluent API. The target must be a variable identifier; a property, literal or
  other expression is `INVALID_SPEC` at `/…/1`. An empty `elements` array is
  `INVALID_SPEC` at the elements array; a duplicate key is `INVALID_SPEC` at the
  repeated key; a key outside the identifier rule is `INVALID_SPEC` at the key.
  Unknown element tags and bad arities are `INVALID_SPEC` at the element's JSON
  Pointer.
- A typed literal is an expression, not a member of a `["lit", ...]`
  container: write `["list", [["lit_date", "2026-11-01"], ...]]` to get typed
  list elements, while a temporal value nested inside a `["lit", [...]]` list
  or object is an ordinary JSON string. The Rust builder follows the same rule:
  a `lit_*` value inside a `LiteralValue::List`/`Map` container degrades to the
  plain ISO string (and a nested Point to its `{latitude, longitude[, height]}`
  / `{x, y[, z]}` map), exactly as `["lit", ...]` exports it. The Python fluent
  API also follows the rule: a `datetime` inside a Python list or dict binds as
  the same plain value origin/main used, a `timedelta`/`Duration` or `Point`
  there is refused (origin/main refused them too), and only a scalar value or an
  explicit `["list", ...]` descriptor produces typed elements.
- A `lit_*` temporal value must be a valid ISO-8601 string with a four-digit
  year; an invalid value is rejected with `INVALID_SPEC` at the value element.
  A `lit_point` payload must be an array of three or four numbers, using one of
  the SRIDs `4326`, `7203`, `4979`, or `9157` with finite coordinates that
  match the dimensionality; a bad arity, SRID, non-finite coordinate or
  out-of-range WGS-84 coordinate is `INVALID_SPEC` at the coordinate path.
- A merge `ON CREATE SET` / `ON MATCH SET` entry is exactly
  `[variable, property, value_expression]`.
- A `bin` operator is one of the operators in the table above; anything else is
  rejected at the operator element.

### Label predicates

`["label", variable, labels]` tests whether the node or relationship bound to
`variable` has the listed labels. `labels` is a non-empty array of strings and
**every** label must be present, matching the Cypher conjunction spelling
`i:A:B` (not a disjunction). The variable is an ordinary variable reference and
follows the scope rules in [Clause order and scope](#5-clause-order-and-scope);
an unbound variable is `INVALID_SPEC` at the variable element's pointer.

```json
["label", "i", ["TextNode"]]
```

OpenCypher and ISO GQL can test node and relationship labels directly. Apache
AGE rejects `i:TextNode` in `WHERE`, so it renders the equivalent
`label(i) = 'TextNode'` (joined with `AND` for several labels), which AGE
accepts for both nodes and relationships. SQL:PGQ has no label test in a
`WHERE` clause, so it raises `UNSUPPORTED_FEATURE` for this expression; write
the label on the element pattern instead.

### Expression arrays are always tagged

An expression position never accepts an untagged JSON array. Every array there
must be a tagged expression descriptor: its first element is a string that is a
known expression tag. The array spelling may be a Python `list` (the JSON form)
or a `tuple` (the form the Python SDK emits), and the tag rule is the same for
both.

Valid (a literal list, and a list whose items are expressions):

```json
["lit", [1, 2, 3]]
["list", [["lit", 1], ["lit", 2], ["lit", 3]]]
```

Invalid (`INVALID_SPEC` at the path of the array itself):

```json
[1, 2, 3]
```

An empty array, a non-string first element and an unknown first string (for
example `["propp", "p", "age"]` or `["red", "green"]`) are all rejected. Write a
literal list as `["lit", [...]]`; write a list whose items are expressions as
`["list", [...]]`.

### `where`: one expression or a list of expressions

The schema allows `where` to be either one `Expression` or an array of
`Expression`s. A single expression is itself a JSON array starting with its tag
string, so the form is chosen deterministically from the first element:

| `where` value | Meaning |
| :--- | :--- |
| `[]` | An empty predicate list; no predicate is emitted. |
| `["bin", ...]` (first element is a string) | One expression. |
| `[["bin", ...], ["bin", ...]]` (first element is an array or object) | A list of expressions. |
| anything else, such as `[1, 2, 3]` | `INVALID_SPEC` at the `where` path. |

These two forms compile to identical Cypher:

```json
"where": ["bin", "gt", ["prop", "f", "age"], ["lit", 21]]
"where": [["bin", "gt", ["prop", "f", "age"], ["lit", 21]]]
```

The rule is the same for `matches[i].where` and `with_clauses[i].where`, and for
the Python tuple spelling of either form. An empty array remains an empty
predicate list in both spellings.

### Projection items

Root `projections` and `with_clauses[i].projections` both contain projection
items with one of five exact shapes:

| Shape | Description |
| :--- | :--- |
| `["wildcard"]` | Project every variable in scope: `WITH *` or `RETURN *`. The array is exactly one item. A wildcard must be the first item of its projection list, has no alias and no aggregation, may appear at most once per clause, and may be combined with other items (`["wildcard"]` plus `["field", "p", "age", "age"]` compiles to `WITH *, p.age AS age`). When a wildcard is present, each extra item's output name must be distinct from the wildcard-expanded in-scope names and from the other extras: `["wildcard"]` plus `["field", "p", "name", "p"]` is `INVALID_SPEC` at the extra item. The output name is the alias when present, otherwise the emitted column name (`p.name` for `["field", "p", "name", null]`, not the scope name `name`). |
| `["field", variable, property, alias]` | Project `variable.property` as `alias`. `alias` is a string or `null`. |
| `["expr", expression, alias]` | Project an expression as `alias`. `alias` is a string or `null`; when it is `null`, an outer `["alias", expression, name]` supplies it. |
| `["agg", variable, property, func, alias]` | Legacy aggregate `variable.property`. `func` is one of `count`, `count_distinct`, `sum`, `avg`, `min`, `max`, `collect`, `collect_distinct`. A `property` of `"*"` (or `""`) aggregates the variable itself, so `["agg", "p", "*", "count", "n"]` compiles to `COUNT(p) AS n`. |
| `["agg", expression, func, alias]` | Aggregate an arbitrary expression. `func` is the same enum, so `["agg", ["bin", "*", ["prop", "r", "amount"], ["prop", "r", "qty"]], "sum", "revenue"]` compiles to `SUM(r.amount * r.qty) AS revenue`. The exporter keeps the legacy 5-element form whenever the expression is a property access or a bare variable, and uses this 4-element form only for other expressions. |

A `collect_distinct` aggregate lowers to `COLLECT(DISTINCT expr)` on `cypher`, `cypher_25`, `falkordb`, `age`, and `iso_gql`. On `sql_pgq` and `duck_pgq`, `collect_distinct` compiles to a null-filtered distinct array aggregate with an empty-array default (`COALESCE(ARRAY_AGG(DISTINCT expr) FILTER (WHERE expr IS NOT NULL), ...)`); a whole-entity `collect(DISTINCT n)` is `UNSUPPORTED_FEATURE` there, exactly like `collect(n)`. An aggregate nested inside another aggregate's expression (for example `SUM(COUNT(x))`) is rejected with `INVALID_SPEC` from a Query Spec document and with `INVALID_CLAUSE` on the fluent/AST path. The guard covers projection expressions, `ORDER BY` items, a `WITH` clause's `where`, `SET`/mutation values, and a pattern comprehension's path predicates and property maps; compute the inner aggregate in a `WITH` clause first.

An `["alias", expression, name]` name takes effect in an `expr` projection (or
as the projection's explicit alias). The wrapper is accepted only inside a
projection; in any other expression position it is `INVALID_SPEC` at the
wrapper's path. Every shape above is exact: an `agg` item with fewer than four
items is `INVALID_SPEC` at the projection item's path, an `agg` item with more
than five items is `INVALID_SPEC` at the extra item's path, and a five-item `agg`
whose index 1 is not a string is `INVALID_SPEC` at `/projections/<i>/1`. Each
message names both aggregate shapes: `[agg, expression, func, alias]` or
`[agg, variable, property, func, alias]`. A `wildcard` item accepts no extra
items: `["wildcard", ...]` is `INVALID_SPEC` at the item path.

A wildcard compiles to `WITH *` / `RETURN *` on `cypher`, `cypher_25`,
`falkordb`, and `iso_gql`, and `WITH *` also compiles on `age`. `RETURN *` is
`UNSUPPORTED_FEATURE` on `age`, because the outer PostgreSQL `cypher()` call
needs an explicit `AS (column agtype, ...)` list, and both `WITH *` and
`RETURN *` are `UNSUPPORTED_FEATURE` on `sql_pgq` and `duck_pgq`, because
`GRAPH_TABLE ... COLUMNS` requires explicit scalar columns. The importer also
accepts the older `["expr", ["ident", "*"], alias]`,
`["expr", ["prop", "*", ""], alias]`, and `["field", "*", "", null]`
spellings as the same wildcard; top-level `["ident", "*"]` and
`["prop", "*", ""]` are not projection tags and stay `INVALID_SPEC` unknown
tags. The exporter always writes `["wildcard"]`.

### Aggregations are projection items only

`agg` is not an expression tag. It is accepted only as a projection item in
root `projections` and `with_clauses[i].projections`. An `agg` array anywhere
in an expression position (inside `where`, `order_by`, a `set` value, a
function argument, a binary or unary expression, or a path property map) is
rejected with `INVALID_SPEC` at the array's own path. The message names the
misuse directly: aggregations are only valid as projection items, so move the
aggregate into a projection list or a `WITH` clause. It is not the generic
unknown-tag hint about `["lit", [...]]`.

The Python fluent API raises the same rule at construction or at the call that
uses the aggregation. `p.id.count() > 2`, `~p.id.count()`, `fn.size(p.id.count())`,
`q.where(p.id.count())`, `q.order_by(p.id.count())` and `q.set(x=p.id.count())`
raise `VoyagerError` with code `INVALID_CLAUSE` and the message
"aggregations are only valid in WITH/RETURN projections".
`q.return_(count=p.id.count())` and `q.with_(count=p.id.count())` remain valid.

A function-form aggregate (for example `["fn", "count", [expr]]`) is an
ordinary expression rather than an `agg` projection item, but the Cypher-family
dialects and ISO GQL also reject it in a `MATCH`/`OPTIONAL MATCH` `where` and in
an `order_by` whose preceding `with`/`return` projection contains no aggregate
(including when it is nested inside a map, `case`, list, function or
arithmetic expression). The consumer reports `INVALID_SPEC` at the document
root; the fluent builder reports `INVALID_CLAUSE`. Compute the aggregate in a
`WITH` and filter or order by its alias, for example
`WITH p, count(p) AS c WHERE c = 1 RETURN p.name` or
`WITH p, count(p) AS c ORDER BY c RETURN p.name`. For this decision a projection
counts as aggregating when an aggregate appears anywhere in its expression, and
a `COUNT { }`, `EXISTS { }` or `COLLECT { }` subquery projection also counts as
aggregating, so `RETURN count(p) + 1 AS c ORDER BY sum(p.age)`,
`RETURN {c: count(p)} AS m ORDER BY sum(p.age)` and
`RETURN COUNT { MATCH (q:Person) RETURN q.name } AS c ORDER BY count(p)` keep
compiling. The ORDER BY scope rule itself is unchanged from the base release
(only a typed or top-level aggregate projection collapses the visible names),
so these wrapped and subquery projections compile to the same text as before.
An aggregate in a `WITH` or `RETURN` projection, a `WITH ... WHERE` on an
aggregate alias, and an `order_by` of a projected expression or alias keep
compiling. The guard runs on the optimized query: a predicate the default
optimizer folds away (for example `false AND count(p) = 1`) compiles, while the
same raw predicate with optimization disabled is refused. The guard recognises
this fixed, case-insensitive list of aggregate function names: `count`,
`count_distinct`, `countdistinct`, `sum`, `avg`, `min`, `max`, `collect`,
`collect_list`, `stdev`, `stdev_samp`, `stdev_pop`, `stdevp`, `percentile`,
`percentile_cont`, `percentile_disc`, `percentilecont`, and `percentiledisc`.
Namespaced or vendor aggregates outside that list (for example `apoc.agg.*`) are
not detected by the guard and are passed through to the engine, which rejects a
misplaced call at runtime.

### Linear clauses

`linear_clauses` is an ordered list of clause entries emitted between the
`MATCH` clauses and the first `WITH`:

| Shape | Description |
| :--- | :--- |
| `["let", variable, expression]` | Bind `variable` to `expression` (`LET` in ISO GQL, a projected expression in openCypher-style output). |
| `["filter", predicate]` | Filter the current rows by `predicate` (a bare `WHERE`/`FILTER`). |

Neither entry accepts extra items. A `let` variable must be new: re-binding a
name that is already in scope is rejected with `INVALID_SPEC` at the variable
position (`/linear_clauses/<i>/1` or `/pipeline/<i>/linear/1`), because the
openCypher lowering `WITH *, <expression> AS <variable>` would duplicate an
output column that Neo4j and FalkorDB silently replace and Memgraph rejects.

---

## 5. Clause order and scope

The consumer emits clauses in a fixed order, whatever order the document's keys
use. Every variable reference must resolve at the point its clause is emitted;
a spec that depends on a different order is rejected with `INVALID_SPEC` at the
offending identifier (or at the expression containing it) instead of being
silently reordered.

The emission order is:

1. `load_csv`
2. `unwinds` (in list order)
3. `matches` (in list order)
4. `linear_clauses` (`let` and `filter`, in list order)
5. `with_clauses` (in list order)
6. `mutations` (in list order)
7. the final `RETURN`: `projections`, then `order_by`, then `skip` and
   `limit`

The scope rules follow that order:

- A `load_csv` or `unwinds` alias is bound from its clause onward.
- A match path binds its node variables, edge variables and `path_variable` for
  the rest of the query. `matches[i].where` sees the variables of its own paths
  and everything bound before the match.
- A linear `let` binds its variable only from that entry onward. A `filter` sees
  the bindings of the entries before it.
- A `WITH` clause replaces the visible names with the ones it projects. A bare
  variable projection without an alias (`["expr", ["ident", "p"], null]`) keeps
  that variable. Every aliased projection keeps only its alias: a bare variable
  projected as `["expr", ["ident", "p"], "x"]` keeps `x`, and
  `["field", "p", "name", "n"]` keeps `n` and drops `p`. `load_csv`, `unwinds`,
  match and `let` names are dropped by a `WITH` unless the clause projects them.
- A `WITH *` keeps every variable in scope and then adds the aliases of its
  other items; its `where`, `order_by`, `skip` and `limit` see that carried
  scope. `WITH *` and `RETURN *` require at least one variable in scope
  (`INVALID_SPEC` at the wildcard item otherwise). A wildcard must be the first
  item of its `WITH`/`RETURN` list (`INVALID_SPEC` at the wildcard item
  otherwise), and when it is present an extra item must not repeat a
  wildcard-expanded name (`INVALID_SPEC` at that extra item). A `RETURN *` in a
  `UNION` branch is `INVALID_CLAUSE` on the builder path and `INVALID_SPEC` at
  the branch (`/union/<i>`) from the spec consumer, because branches must name
  the same columns in the same order. The duplicate-output rule covers the
  projection list it validates; a fluent `LET` that re-binds a name already in
  scope is not covered by the wildcard duplicate rule.
- A `WITH` projection item that is not a bare variable must have an alias. The
  consumer rejects an unaliased `["field", "p", "name", null]`, a 5-element
  `["agg", ...]` without an alias, a 4-element `["agg", expression, func,
  null]` without an alias, or a non-identifier `expr` projection without an
  alias, at the projection item's pointer. Only a bare variable may be projected without
  one. `RETURN` projections keep working without aliases.
- `with_clauses[i].where` and `with_clauses[i].order_by` see the names that
  clause projects plus the names that were in scope before the `WITH`. When the
  `WITH` is `DISTINCT` or contains an aggregation, both see only the projected
  names, and a reference to a pre-`WITH` name is rejected with `INVALID_SPEC`:
  a `WITH` with `DISTINCT` or an aggregation only exposes the names it projects.
  The clauses after the `WITH` always see only the projected names.
- Under `DISTINCT` or an aggregation, `where` and `order_by` may still repeat a
  projected expression. The expression may match a projection exactly
  (`WITH DISTINCT p.city AS city ORDER BY p.city`) or appear inside a larger
  expression (`WHERE p.city IS NOT NULL`, `ORDER BY p.city + 1`,
  `ORDER BY toUpper(p.city)`), and property access on a projected variable is
  allowed (`RETURN DISTINCT p ORDER BY p.city`). Every other pre-`WITH` or
  pre-`RETURN` variable is still rejected, including a variable that appears
  next to a projected expression (`ORDER BY p.city + p.age`). The repeated
  expression is evaluated from the projected column, so an alias may also be
  used directly.
- Mutations and the final `projections` see the scope after the last `WITH`
  (plus variables the earlier mutations created). Root `order_by` may
  additionally use the names the `RETURN` projects. When the root `RETURN` is
  `DISTINCT` or contains an aggregation, root `order_by` sees only the names the
  `RETURN` projects, with the same repeat-a-projected-expression rule as a
  `WITH`: `RETURN DISTINCT p.city ORDER BY p.city` and
  `RETURN p.city, COUNT(p) AS c ORDER BY p.city` are accepted, and a repeated
  aggregate expression such as `RETURN COUNT(p) AS c ORDER BY count(p)` is
  accepted too.
- Variables bound inside an `exists`/`count` subquery or a `pattern_comp` path
  are local to that construct, though the construct may read outer variables.
  A `list_comp` iteration variable is visible only in that comprehension's
  `where` and map expressions.
- Parameters (`param`) and literals (`lit`) never need a binding.

### Ordered pipelines (`pipeline`)

The legacy flat keys describe unordered clause buckets that the consumer emits in
the fixed order above. When the order is significant and cannot be expressed by
that fixed order, use the top-level `pipeline` array instead. Each item is a
single-key tagged object, and clauses emit in list order:

```json
{
  "spec_version": 1,
  "pipeline": [
    {"match": {"paths": [[["node", "p", ["Person"]]]]}},
    {"with": {"projections": [["expr", ["ident", "p"], null]]}},
    {"match": {"paths": [[["node", "q", ["Person"]]]]}},
    {"return": {"projections": [["field", "p", "name", null], ["field", "q", "name", null]]}}
  ]
}
```

Compiles on: `cypher`, `cypher_25`, `falkordb`, `iso_gql`, `age`.

That document compiles to `MATCH (p:Person) WITH p MATCH (q:Person) RETURN
p.name, q.name`. The tagged items are `load_csv`, `unwind`, `match`, `linear`,
`with`, `mutation`, `call`, `call_subquery`, and `return`. `unwind` accepts either a parameter-name
string or a full expression, so `{"unwind": [["prop", "p", "tags"], "tag"]}`
compiles to `UNWIND p.tags AS tag`. The `return` item carries `projections` and
the optional `distinct`, `order_by`, `skip`, and `limit`, and it must be the
last item.

`pipeline` is mutually exclusive with every legacy clause key (`load_csv`,
`unwinds`, `matches`, `mutations`, `with_clauses`, `linear_clauses`,
`projections`, `distinct`, `order_by`, `skip`, and `limit`) and with `union` /
`union_all`; a document that combines them is rejected with `INVALID_SPEC`.
`execution_mode` stays on the document root. A pipeline with no items is
rejected at `/pipeline`, an unknown or multi-key pipeline item is rejected
at the item's own pointer, and a pipeline that ends in `with` without a
mutation or `return` item after it is rejected at `/pipeline/<i>` with the same
"a query ending in WITH needs root projections" message as the flat rule. A
pipeline whose last item is not a `with` but which follows an unclosed `with`
(for example a `match` after a `with`) is rejected at the trailing item's
`/pipeline/<i>` and the message names that item.
Scope errors inside a pipeline carry a JSON Pointer below the offending item's
`/pipeline/<i>` prefix.

A `call_subquery` item is an anonymous `CALL [(imports)] { query }` clause:

```json
{"call_subquery": {"query": {"matches": []}, "import": ["p"], "in_transactions": false, "batch_size": null}}
```

`query` is required and is a complete query spec object. `import` defaults to
`[]` and lists the outer variables the body may read; an unknown or duplicate
import is `INVALID_SPEC` at `/pipeline/<i>/call_subquery/import/<j>`. The body's
RETURN aliases are bound for later clauses and must not shadow an outer name; a
shadowing alias is `INVALID_SPEC` at `/pipeline/<i>/call_subquery/query`. Every
RETURN column in the body needs an explicit alias and the body may not use
`RETURN *`. A body with a RETURN must be followed by a `return` or `mutation`
item, otherwise it is `INVALID_SPEC` at `/pipeline/<i>/call_subquery`. A unit
body may end the pipeline, but a unit body followed only by `linear` items (a
`filter` or `let` tail, including the filter a post-call `.where()` lowers to)
is `INVALID_SPEC` at `/pipeline/<i>/call_subquery` because the statement would
end in `WITH * WHERE`/`FILTER`. An empty `query` object or an empty body
`pipeline` is rejected as `INVALID_SPEC` at the nested pointer.
`in_transactions` defaults to `false`. `batch_size` defaults to `null`, must be
a positive integer that fits in a signed 64-bit integer, and is only valid with
`in_transactions`; either violation is `INVALID_SPEC` at
`/pipeline/<i>/call_subquery/batch_size`. The Cypher-family dialects emit the
legacy `CALL { WITH <imports> ... }` form on `cypher`/`falkordb` and the
variable-scope `CALL (<imports>) { ... }` form on `cypher_25`/`iso_gql`.
`IN TRANSACTIONS` is emitted only on `cypher`/`cypher_25`; `falkordb`, `iso_gql`,
`age`, `sql_pgq` and `duck_pgq` return `UNSUPPORTED_FEATURE`.

`Query.to_spec_dict()` exports the legacy flat keys whenever they can
represent the query and uses `pipeline` otherwise (a non-canonical clause
order or a non-parameter `UNWIND`), so existing single-stage documents keep the
legacy flat key names and shape. A bare-variable projection exports as
`["expr", ["ident", variable], alias]` instead of the older
`["expr", ["prop", variable, ""], alias]`; the consumer still accepts the
older form. A second `LOAD CSV` is refused by the builder before export.

### Set combinations (`union` / `union_all`)

Use top-level `union` or `union_all` with two or more nested Query Spec objects
(the branches):

```json
{
  "spec_version": 1,
  "union_all": [
    {"matches": [{"paths": [[["node", "p", ["Person"]]]]}],
     "projections": [["field", "p", "name", "name"]]},
    {"matches": [{"paths": [[["node", "p", ["Employee"]]]]}],
     "projections": [["field", "p", "name", "name"]]}
  ],
  "order_by": [[["ident", "name"], true]],
  "limit": 5
}
```

Compiles on: `cypher_25`, `iso_gql`, `age`, `sql_pgq`, `duck_pgq`; openCypher and FalkorDB cannot order the combined UNION result.

Whole-union `order_by`, `skip`, `limit`, and `execution_mode` stay on the union
root; a flat branch carries its own `order_by`/`skip`/`limit` at the branch
root, while a pipeline branch carries them on its `return` item. Every branch
must end with a `RETURN`, return the same number of columns, and use the same
output column names in the same order. A mismatch is rejected with
`INVALID_SPEC` at the offending branch pointer (`/union/<i>` or
`/union_all/<i>`). An unaliased literal projection in a branch is rejected at
that branch pointer too: it compiles to a generated parameter whose name
differs between branches, so add `AS <name>`. The two keys cannot both be
present, and neither can be combined with `pipeline` or with a legacy clause
key; the error names the offending key (for example `/union_all`, `/union`,
`/pipeline`, or the legacy key). Fewer than two branches is rejected at the
union key.

A branch may be a pipeline that contains a procedure
call, including the first branch: each branch is its own query part, so the
call-in-branch rule does not depend on the branch position. The branch still
has to end with a `RETURN`, and a pipeline that ends in `call` after another
item is rejected at `/union/<i>/pipeline/<j>/call` like any other pipeline.

A whole-union `order_by` may only name an output column: write
`[["ident", name], direction]`. The name is compared to the output column name
exactly, so `[["ident", "name.length"], direction]` is not the output column
`name` and is rejected at `/order_by/<i>`; an output column whose alias is
literally `a.b` matches `[["ident", "a.b"], direction]` and is accepted. Any
other expression, including the `[variable, property, direction]` form and a
property expression such as
`[["prop", name, "length"], direction]`, is rejected at `/order_by/<i>`,
because the combined result exposes only the output column names. A projection
alias may be a dotted name such as `a.b`; it is accepted only as a bare
reference, and emitters quote it as a single delimited identifier
(backtick-quoted on the Cypher-family dialects and Apache AGE, double-quoted on
ISO GQL, SQL:PGQ and DuckPGQ) in its declaration and in later
`WITH`/`RETURN`/`order_by` references, for example
``RETURN p.name AS `a.b` ORDER BY `a.b` `` or
``WITH p.name AS `a.b` RETURN `a.b` ``. Using a dotted alias inside a non-bare
expression (arithmetic, a function argument, a list or map, `CASE`, a comparison
or another larger expression) is refused with `INVALID_CLAUSE` (builder) or
`INVALID_SPEC` at the document root (spec), because Apache AGE and SQL:PGQ cannot
resolve a quoted dotted output alias inside a projected expression; rename it
with a plain alias or compute the expression in an earlier `WITH`. SQL:PGQ and
DuckPGQ expose an unaliased property projection under
the SQL column name (`name` for `p.name`), so a whole-union `order_by` on an
unaliased property needs an explicit branch alias; `[ ["ident", "p.name"],
direction ]` is rejected with `INVALID_SPEC` there. A
nested union branch
cannot carry its own `order_by`, `skip`, or `limit`; the outer union flattens
its branches, so the error points at `/union/<i>` (or `/union_all/<i>`) and
whole-union ordering and pagination belong on the root. A union branch also
cannot carry `execution_mode`; it applies to the whole statement, so it belongs
on the union root and is rejected at `/union/<i>/execution_mode`.

Whole-union `order_by`, `skip`, or `limit` is `UNSUPPORTED_FEATURE` on
openCypher and FalkorDB (order and page each branch instead); Cypher 25 and ISO
GQL lower it to `NEXT RETURN`, and Apache AGE, SQL:PGQ, and DuckPGQ lower it to
an outer SQL clause. On Apache AGE a parameterised whole-union `skip`/`limit`
is `UNSUPPORTED_FEATURE`; use a literal row count. Multi-stage `pipeline`
clauses remain `UNSUPPORTED_FEATURE` on SQL:PGQ and DuckPGQ.

### Procedure calls (`call`)

A procedure call is `CALL name(arguments) [YIELD ...]`. The `#/$defs/ProcedureCallSpec`
object has three keys, and the object is closed:

```json
{
  "spec_version": 1,
  "pipeline": [
    {"match": {"paths": [[["node", "p", ["Person"]]]]}},
    {"call": {"name": "db.labels", "yield": ["label"]}},
    {"return": {"projections": [["expr", ["ident", "label"], null]]}}
  ]
}
```

Compiles on: `cypher`, `cypher_25`, `falkordb`, `iso_gql`, `age`; SQL:PGQ and DuckPGQ have no procedure calls.

That document compiles to `MATCH (p:Person) CALL db.labels() YIELD label RETURN
label`.

- `name` (required) is one or more identifiers joined by single dots
  (`db.labels`, `apoc.path.expandConfig`, `db.index.vector.queryNodes`), using
  the same Unicode-letter/digit/`_` rule as every other identifier. Any other
  character, a leading or trailing dot, and an empty name are `INVALID_SPEC` at
  `/call/name` (or `/pipeline/<i>/call/name`), so a name can never carry
  statement text.
- `arguments` (default `[]`) is a list of expression descriptors, exactly the
  expressions any other argument position accepts. A literal argument is bound
  as a parameter, so `["lit", "idx"]` becomes `$__v0`; an `["ident", ...]`
  argument may only read a name bound by an earlier clause (a root call has
  none).
- `yield` (default `[]`) is a list of `"<identifier>"` or
  `"<identifier> AS <identifier>"` entries separated by single ASCII spaces
  (the `AS` keyword is case-insensitive). Tabs, newlines, extra spaces and
  surrounding whitespace are `INVALID_SPEC` at `/call/yield/<j>`. The yielded
  name, the alias when given, is what later clauses can read; any other name is
  `INVALID_SPEC` at the reference. A malformed entry is `INVALID_SPEC` at
  `/call/yield/<j>`, and a repeated output name (the alias when given, otherwise
  the field) or an output name already bound by an earlier clause is
  `INVALID_SPEC` at that entry because the engines reject the duplicate variable
  declaration; rename it with `<field> AS <alias>`.

A root `"call"` is the whole statement and cannot be combined with `matches`,
`pipeline`, `union`, `union_all`, or any legacy clause key; the error is
`INVALID_SPEC` at the conflicting key. To run a call next to other clauses, put
`{"call": ...}` in a `pipeline`. A pipeline whose last item is a `call` after
another item needs a following `return` or `mutation` item; without one the
document is `INVALID_SPEC` at `/pipeline/<i>/call`, because Neo4j, Memgraph and
Apache AGE reject a query that ends with `CALL` (only FalkorDB would run it). A
pipeline with a single `call` item is the standalone form and stays valid.
`execution_mode` is allowed on a root call, so `{"call": ...}` with
`"execution_mode": "explain"` compiles to `EXPLAIN CALL ...` on `cypher`,
`cypher_25`, `falkordb`, and `iso_gql`.

A procedure call keeps the bindings of the clauses before it and adds its
yielded names, like `CALL` in Neo4j, Memgraph, and FalkorDB. It does not drop
and re-project the earlier names the way a `WITH` does. A predicate written
right after a call in the fluent API filters that call only and is emitted as
the equivalent linear filter before the next clause starts, so a following
mutation or call never runs unfiltered. The filter is `WITH * WHERE
<predicate>` on `cypher`, `falkordb` and `age`, and `FILTER <predicate>` on
`cypher_25` and `iso_gql`; write the same shape in a document with a `linear`
filter item or an explicit `with` item, followed by a `return` or `mutation`
item when the call is not the whole query.

`Query.vector_search(...)` and `Query.fulltext_search(...)` lower to the same
`AstNode::ProcedureCall`, so `Query.to_spec_dict()` exports them as a `call`
document and the document round-trips to the identical statement and
parameters.

Engine support follows live probes. `cypher` (Neo4j and Memgraph), `cypher_25`
(Neo4j 2026), `falkordb`, `iso_gql`, and `age` emit a standalone call and a call
inside a pipeline that closes with a `return` or a write clause. Apache AGE
keeps the call inside its `cypher(...)` wrapper and reads `CALL` as a
PostgreSQL function call, so `CALL pg_catalog.pi() YIELD pi` runs while
`CALL db.labels()` fails with `schema "db" does not exist`. `sql_pgq` and
`duck_pgq` refuse every well-formed procedure call with `UNSUPPORTED_FEATURE`,
because a SQL/PGQ `GRAPH_TABLE` has no procedure call at all; a malformed name
or yield entry is reported as `INVALID_SPEC` before that refusal. Memgraph
shares the `cypher` dialect, and its own procedures (for example
`mg.procedures()`) are called the same way; a procedure that only Neo4j
provides still compiles and then fails at runtime there.

### Filter after `WITH`

The `linear_clauses` key is emitted before `with_clauses`, so a filter cannot read an
alias that a later `WITH` defines. This document is rejected at
`/linear_clauses/0/1/2/1`:

```text
{"spec_version": 1,
 "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
 "with_clauses": [{"projections": [["field", "p", "name", "n"]]}],
 "linear_clauses": [["filter", ["bin", "gt", ["ident", "n"], ["lit", 0]]]],
 "projections": [["expr", ["ident", "n"], null]]}
```

The error says `variable 'n' is not in scope here: linear clauses are emitted
before WITH clauses; move the reference into with_clauses[0].where ...`. Express
the filter in the `WITH` that defines the alias:

```json
{
  "spec_version": 1,
  "matches": [{"paths": [[["node", "p", ["Person"]]]]}],
  "with_clauses": [
    {
      "projections": [["field", "p", "name", "n"]],
      "where": ["bin", "gt", ["ident", "n"], ["lit", 0]]
    }
  ],
  "projections": [["expr", ["ident", "n"], null]]
}
```

Compiles on: `cypher`, `cypher_25`, `falkordb`, `iso_gql`, `age`; SQL:PGQ and DuckPGQ do not support intermediate WITH pipelines.

That compiles to `MATCH (p:Person) WITH p.name AS n WHERE n > $__v0 RETURN n`.

### Mutations after `WITH`

Mutations are emitted after `with_clauses`, so they see the last `WITH`'s
projected names. A mutation that targets a match variable the last `WITH` did
not project is rejected at the mutation's target:

```text
{"spec_version": 1,
 "matches": [{"paths": [[["node", "p", ["Person"]]], [["node", "q", ["Person"]]]]}],
 "with_clauses": [{"projections": [["field", "p", "name", "n"]]}],
 "mutations": [["set", "q", "age", ["lit", 30]]],
 "projections": [["expr", ["ident", "n"], null]]}
```

The error is at `/mutations/0/1`: `variable 'q' is not in scope here: the last
WITH clause (with_clauses[0]) does not project 'q'; add it to that clause's
projections`. Add the bare variable `["expr", ["ident", "q"], null]` to the
`WITH` projections (or move the mutation before the `WITH` by removing the
`WITH` from the pipeline) to make the target visible.

---

## 6. DML Mutations

Mutation tuples within `mutations`:

- **CREATE**: `["create", paths_list]`
- **MERGE**: `["merge", path_steps, on_create_sets, on_match_sets]`
- **SET**: `["set", variable, property, value_expression]` (property assignment) or `["set", variable, map_expression]` (map merge: `SET variable += map`)
- **DELETE**: `["delete", detach_bool, [target_vars...]]`
- **REMOVE**: `["remove", variable, property]`

---

## 7. Target Dialect Parity

Any valid `spec` compiled with `compile_query_from_spec(spec, dialect="cypher" | "cypher_25" | "iso_gql" | "sql_pgq" | "apache_age")` produces the exact same parameter-isolated SQL/Cypher statement as the fluent `Query` builder API.

### Dialect names

The `dialect` argument is matched case-insensitively and accepts these aliases:

| Emitter | Accepted names |
| :--- | :--- |
| openCypher | `cypher`, `opencypher`, `neo4j`, `memgraph`, `falkordb`, `falkor` |
| Cypher 25 | `cypher_25` |
| ISO GQL | `iso_gql`, `gql` |
| SQL:PGQ | `sql_pgq`, `pgq`, `duckpgq`, `sql` |
| Apache AGE | `age`, `apache_age`, `postgres_age` |

### Per-dialect limits

Not every construct is available in every dialect. Unsupported constructs raise
`UNSUPPORTED_FEATURE` instead of being silently dropped or emitting a partial
statement (for example `UNWIND`, `WITH`, `LET`/`FILTER` and DML mutations in
SQL:PGQ):

- `load_csv` renders only in openCypher; Apache AGE raises `UNSUPPORTED_FEATURE`
  because its `cypher()` parser cannot parse `LOAD CSV`, and SQL:PGQ and ISO GQL
  raise `UNSUPPORTED_FEATURE` for it as well.
- A multi-stage `pipeline` (for example `MATCH ... WITH ... MATCH`) raises
  `UNSUPPORTED_FEATURE` on SQL:PGQ and DuckPGQ. `UNION` / `UNION ALL` is lowered
  to SQL `UNION` / `UNION ALL` over `GRAPH_TABLE` on those dialects.
- A whole-union `order_by`/`skip`/`limit` raises `UNSUPPORTED_FEATURE` on
  openCypher and FalkorDB; Cypher 25 and ISO GQL use `NEXT RETURN`, and Apache
  AGE, SQL:PGQ, and DuckPGQ use an outer SQL clause.
- SQL:PGQ raises `UNSUPPORTED_FEATURE` for `optional: true` on a match,
  `exists`/`count` subqueries, `list_comp`, `pattern_comp`, the label predicate
  expression (`label`), and the `=~` regex operator. Root `distinct: true`
  emits `SELECT DISTINCT`.
- ISO GQL raises `UNSUPPORTED_FEATURE` for `MERGE` whose `ON CREATE SET` and
  `ON MATCH SET` assignments differ, for `["delete", true, [...]]`
  (`DETACH DELETE`), and for the `=~` regex operator.
- ISO GQL quantifies a single edge on the edge itself (`-[r]->{1,3}`), the same
  per-edge form used by openCypher multi-edge paths.

A compile-time failure in any dialect still raises `VoyagerError` with
`UNSUPPORTED_FEATURE`/`UNSUPPORTED_DIALECT` or `INVALID_SPEC`, never a bare
`ValueError`.
