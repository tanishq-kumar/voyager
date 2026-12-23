# Statement Governance Corpus

Shared, versioned JSONL corpus for comparing statement-classification, guardrail,
migration-safety, bridge, and identifier behaviour across Rust, CLI, driver, and
Python surfaces.

## Format

Each line in `NN_*.jsonl` is a JSON object with:
- `id`: stable case identifier (`<suite>-<nnn>`)
- `suite`: suite name matching the file stem
- `kind`: one of `statement`, `compiled`, `compiled_malformed`, `spec_doc`,
  `query_op`, `migration_raw`, `migration_declarative`, `migration_runner`,
  `ddl_identifier`, `ast_query`
- `targets`: list of target names (`cypher_neo4j`, `cypher_memgraph`,
  `cypher_falkordb`, `cypher_relate`, `cypher_bolt_ambiguous`, `iso_gql`,
  `postgres_pgq`, `age`, `duck_pgq`, `unknown`)
- `category`: neutral classification tag (e.g. `read_query`,
  `must_not_refuse`, `known_refusal`, `unchanged_caution`, `valid_identifier`)

Additional suites can be supplied at runtime via `--extra-corpus-dir` or
`VOYAGER_EXTRA_CORPUS_DIR`.
