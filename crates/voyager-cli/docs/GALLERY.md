# Voyager CLI GIF gallery

Every GIF is recorded from the current `voyager` binary with VHS from the reproducible tapes in [tapes/](tapes/). See [README.md](README.md) for requirements, fixture seeding and cleanup, and `just gifs`. The tapes put the built binary's directory first on `PATH`, so every recorded command below reads `voyager` with its arguments.

## Getting started

### Build facts and live connections

`doctor` reports build facts, then checks a Neo4j connection and a PostgreSQL 19 SQL/PGQ connection.

```bash
voyager doctor
voyager doctor --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
voyager doctor --uri postgresql://postgres@127.0.0.1:5456/voyager_graph --password-env VOYAGER_PW
```

![doctor](gifs/doctor.gif)

### Startup banner and profile

The shell prints its two-line startup banner, then `:profile` shows the active engine, URI, format and settings.

```text
voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
:profile
```

![Shell startup banner and profile](gifs/shell-startup-banner.gif)

## Shell: tables and types

### Datatype row and `:datatypes off`

Interactive tables show a dimmed datatype row and right-align numeric columns; `:datatypes off` removes the row and restores the previous layout.

```text
voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
MATCH (p:Person) RETURN p.name, p.age, p.active, p.score, p.joined ORDER BY p.age;
:datatypes off
MATCH (p:Person) RETURN p.name, p.age, p.score ORDER BY p.age LIMIT 3;
```

![Shell datatype row](gifs/shell-datatypes.gif)

### Compact cells: node, list, map, point and path

Compact cells prefer identifying node properties (`name` first), format lists, maps and points, and fold middle path hops.

```text
voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
MATCH (p:Person) RETURN p, p.tags, {role: p.role, age: p.age} ORDER BY p.age LIMIT 2;
MATCH (p:Person) RETURN p.name, p.location ORDER BY p.age LIMIT 3;
MATCH path = (a:Path)-[:STEP*3]->(b) RETURN path;
```

![Shell compact cells](gifs/shell-compact-cells.gif)

### Table rendering, truncation and NULL

Nodes and relationships render compactly, long cells truncate with a hint, and `NULL` is dimmed and distinct from the string `"NULL"`.

```text
voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
MATCH (a:Person)-[r:KNOWS]->(b:Person) RETURN a, r, b ORDER BY a.name LIMIT 2;
MATCH (p:Person) RETURN p.name, p.bio, null AS missing, "NULL" AS text ORDER BY p.age LIMIT 2;
```

![Shell table rendering](gifs/shell-table-rendering.gif)

### Expanded records and `auto`

`:expanded auto` switches to vertical record blocks when the table does not fit a narrow terminal; `:expanded on` always uses records, and `auto` returns to a table when it fits.

```text
voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
:expanded auto
MATCH (p:Person) WHERE p.bio CONTAINS "algorithm" OR p.bio CONTAINS "guidance" RETURN p.name, p.bio, p.email ORDER BY p.age;
:expanded on
MATCH (p:Person) RETURN p.name, p.age ORDER BY p.age LIMIT 2;
:expanded auto
MATCH (p:Person) RETURN p.name, p.age ORDER BY p.age LIMIT 2;
```

![Shell expanded records](gifs/shell-expanded.gif)

## Shell: editing and completion

### `:describe` Tab menu

Filtering `:describe` opens its argument menu; Tab moves the highlight and Enter accepts the highlighted label, then Enter runs the command.

```text
voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
:describe P
```

![Shell describe Tab menu](gifs/shell-describe.gif)

### Context-aware completion: labels, relationships and parameters

Completion offers labels after `(n:`, relationship types after `-[r:`, and set `:params` names after `$`.

```text
voyager shell --uri bolt://127.0.0.1:7688
MATCH (p:
MATCH (p:Person)-[r:
:params {"min_age": 40}
MATCH (p:Person) WHERE p.age > $
```

![Shell context-aware completion](gifs/shell-completion-contexts.gif)

### Label-scoped property completion

Tab after `n.` shows only the sampled properties of the labels bound to `n` in the current statement.

```text
voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
MATCH (p:Person) RETURN p.
MATCH (c:Company) RETURN c.
```

![Shell label-scoped property completion](gifs/shell-property-completion.gif)

### History hints

Dimmed inline history hints accept with Right, suppress after a deletion, and Up recalls the previous statement.

```text
voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
MATCH (p:Person) RETURN p.name, p.age ORDER BY p.age;
```

![Shell history hints](gifs/shell-history-hints.gif)

### History search and `:rerun`

`:history MATCH` lists matching numbered entries without changing history; `:rerun 2` loads an entry into the prompt for editing before submitting.

```text
voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
MATCH (p:Person) RETURN p.name ORDER BY p.age LIMIT 2;
MATCH (c:Company) RETURN c.name ORDER BY c.name;
MATCH (p:Person) WHERE p.age > 40 RETURN p.name, p.age;
:history MATCH
:rerun 2
```

![Shell history search and rerun](gifs/shell-history-rerun.gif)

### Multiline editing

Statements without a trailing `;` stay in one multiline buffer with a `...` continuation prompt; Up/Down edit earlier lines before submitting.

```text
voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
MATCH (a:Person)-[r:KNOWS]->(b:Person)
WHERE a.age < 40
RETURN a.name, r.since, b.name
```

![Shell multiline editing](gifs/shell-multiline.gif)

## Shell: meta-commands

### Meta-command menu

Typing `:` opens the meta-command menu; it filters as you type, re-filters on Backspace, and Enter on an optional-argument command shows its state.

```text
voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
:format
```

![Shell meta-command menu](gifs/shell-meta-menu.gif)

### Labels, relationships, indexes and help

`:labels`, `:rels`, `:indexes` and `:help` read the cached schema and print grouped, width-aware usage.

```text
voyager shell --uri bolt://127.0.0.1:7688
:labels
:rels
:indexes
:help
```

![Shell schema meta-commands](gifs/shell-schema-meta.gif)

### Formats, limit and export

`:limit`, `:format json`, `:export` and `:format csv` show row caps, JSON output, atomic export and CSV output.

```text
voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
:limit 2
:format json
MATCH (p:Person) RETURN p.name, p.age ORDER BY p.age;
:export target/gifs/out/shell_export.json
:format csv
MATCH (p:Person) RETURN p.name, p.age ORDER BY p.age;
```

![Shell formats and export](gifs/shell-formats-export.gif)

### Query parameters

`:params` sets, shows and clears parameters used by `$name` references in queries.

```text
voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
:params {"min_age": 40}
:params
MATCH (p:Person) WHERE p.age >= $min_age RETURN p.name, p.age ORDER BY p.age;
:params clear
```

![Shell query parameters](gifs/shell-params.gif)

### Explicit transactions

`:begin` opens a transaction (shown by `[*]` in the prompt), `:rollback` discards the write, and the following query returns zero rows.

```text
voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
:begin
CREATE (:TempTx {name: "Temp Tx", age: 99});
MATCH (p:TempTx {name: "Temp Tx"}) RETURN p.name;
:rollback
MATCH (p:TempTx {name: "Temp Tx"}) RETURN p.name;
```

![Shell explicit transactions](gifs/shell-transactions.gif)

### Automatic schema refresh

`:auto-refresh on` refreshes autocomplete after schema-changing statements and prints a short schema summary.

```text
voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
:auto-refresh on
CREATE (x:TempNote {note: "hi"}) RETURN x.note;
MATCH (x:TempNote {note: "hi"}) DELETE x;
```

![Shell automatic schema refresh](gifs/shell-auto-refresh.gif)

### Timing and `:explain`

`:timing on` prints client and server timings (`server: <1 ms` when reported below one millisecond); `:explain` prints the plan for the last statement.

```text
voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
:timing on
RETURN 1 AS n;
MATCH (p:Person) WHERE p.age > 40 RETURN p.name, p.age;
:explain
```

![Shell timing and explain](gifs/shell-timing-explain.gif)

### Errors and usage checks

Server syntax errors use a caret and code, unknown meta-commands and extra arguments return coded usage errors, and a valid statement still runs afterwards.

```text
voyager shell --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
MATCH (p:Person) RETRUN p.name;
:unknown
:labels extra
:begin extra
RETURN 1 AS ok;
```

![Shell errors](gifs/shell-errors.gif)

### Read-only session

A `--read-only` shell shows `[ro]` in the prompt, refuses mutating statements with `READ_ONLY_VIOLATION`, and still runs reads.

```text
voyager shell --read-only --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW
CREATE (:Blocked {x: 1});
MATCH (p:Person) RETURN p.name, p.age ORDER BY p.age LIMIT 2;
```

![Shell read-only session](gifs/shell-readonly.gif)

## Engines

### Memgraph

The shell connects to Memgraph, shows the singular-aware startup banner, and queries the demo nodes.

```text
voyager shell --uri bolt://127.0.0.1:7688
MATCH (p:Person) RETURN p, p.bio ORDER BY p.age;
```

![Shell on Memgraph](gifs/shell-memgraph.gif)

### FalkorDB

The shell connects over Redis, reports the FalkorDB module version and server version, and queries the graph.

```text
voyager shell --uri redis://127.0.0.1:6379 --graph-name demo
MATCH (p:Person) RETURN p.name, p.age, p.bio ORDER BY p.age LIMIT 3;
```

![Shell on FalkorDB](gifs/shell-falkordb.gif)

### PostgreSQL 19 SQL/PGQ

The shell connects to PostgreSQL 19 with a property graph and runs a `GRAPH_TABLE` query.

```text
voyager shell --uri 'postgresql://postgres@127.0.0.1:5456/voyager_graph?graph=demo' --password-env VOYAGER_PW
SELECT * FROM GRAPH_TABLE (demo MATCH (p IS "Person") COLUMNS (p.name AS name, p.age AS age, p.bio AS bio)) ORDER BY age LIMIT 4;
```

![Shell on PostgreSQL SQL/PGQ](gifs/shell-postgres.gif)

### Apache AGE

The shell connects to Apache AGE, reports `schema: n/a`, and runs a `cypher()` query.

```text
voyager shell --uri 'postgresql://postgres@127.0.0.1:5455/voyager_graph?dialect=age' --password-env VOYAGER_PW
SELECT * FROM cypher('demo', $$ MATCH (p:Person) RETURN p.name, p.age $$) AS (name agtype, age agtype);
```

![Shell on Apache AGE](gifs/shell-age.gif)

## exec, compile, explain and introspect

### `exec` table

`exec` runs a raw statement against a profile and renders a table.

```bash
voyager exec --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW "MATCH (p:Person) RETURN p.name, p.age, p.active, p.score, p.joined ORDER BY p.age"
```

![exec table](gifs/exec-table.gif)

### `exec` table width fitting in a narrow terminal versus `| cat`

On a colour TTY, `exec` fits the table to the terminal width and points at `--format json`; piped through `| cat` it keeps full values.

```bash
voyager exec --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW "MATCH (p:Person) RETURN p.name, p.email, p.bio ORDER BY p.age LIMIT 3"
voyager exec --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW "MATCH (p:Person) RETURN p.name, p.email, p.bio ORDER BY p.age LIMIT 3" | cat
```

![exec narrow table versus cat](gifs/exec-table-narrow.gif)

### `exec --format json` with `column_types`

JSON output streams rows and ends with the `column_types` field as the last key.

```bash
voyager exec --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW -f json "MATCH (p:Person) RETURN p.name, p.age, p.active ORDER BY p.age LIMIT 2"
```

![exec JSON with column_types](gifs/exec-json.gif)

### `exec --format jsonl`

JSONL writes one JSON object per row.

```bash
voyager exec --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW -f jsonl "MATCH (p:Person) RETURN p.name, p.age, p.bio ORDER BY p.age"
```

![exec JSONL](gifs/exec-jsonl.gif)

### `exec --format csv`

CSV writes a header row and escapes text cells that need quoting.

```bash
voyager exec --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW -f csv "MATCH (p:Person) RETURN p.name, p.age, p.score, p.bio ORDER BY p.age"
```

![exec CSV](gifs/exec-csv.gif)

### `validate`, `compile` and `errors`

`validate` checks a Query Spec document, `compile` emits several dialects, and `errors` looks up a diagnostic code offline.

```bash
voyager validate crates/voyager-cli/docs/tapes/sample.spec.json && echo valid
voyager compile crates/voyager-cli/docs/tapes/sample.spec.json -d cypher,sql_pgq,age --graph-name demo
voyager errors INVALID_SPEC
```

![validate, compile and errors](gifs/compile-validate-fmt.gif)

### `explain` and `explain --analyze`

`explain` prints the plan and `--analyze` runs it for runtime metrics.

```bash
voyager explain --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW "MATCH (p:Person) WHERE p.age > 40 RETURN p.name"
voyager explain --analyze --uri bolt://127.0.0.1:7687 --username neo4j --password-env VOYAGER_PW "MATCH (p:Person) WHERE p.age > 40 RETURN p.name"
```

![explain and explain analyze](gifs/explain.gif)

### `introspect`

`introspect` prints a live schema from Memgraph and from PostgreSQL SQL/PGQ.

```bash
voyager introspect --uri bolt://127.0.0.1:7688
voyager introspect --uri 'postgresql://postgres@127.0.0.1:5456/voyager_graph?graph=demo' --password-env VOYAGER_PW
```

![introspect](gifs/introspect.gif)
