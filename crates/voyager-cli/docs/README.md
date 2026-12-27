# Voyager CLI GIF gallery sources

The [GALLERY.md](GALLERY.md) page embeds the GIFs in [gifs/](gifs/); every GIF is recorded from the reproducible VHS tapes in [tapes/](tapes/).

## Recording

Run `just gifs` from the repository root. The recipe:

1. builds the CLI with `cargo build -p voyager-cli` and sets `VOYAGER_BIN` to `target/debug/voyager` (override `VOYAGER_BIN` to use another binary);
2. seeds the demo fixtures on the live test engines with `python3 tapes/gallery_fixtures.py seed`;
3. records every `tapes/*.tape` with `vhs` from `PATH` (and `ttyd` from `PATH`, which VHS uses as its terminal backend), optionally optimising each GIF losslessly with `gifsicle -O3` when available;
4. removes the demo fixtures with `python3 tapes/gallery_fixtures.py cleanup`.

`vhs` and `ttyd` are required. The recipe exits with install hints when either is missing. `python3` is used by the fixture seed/cleanup script, and `VOYAGER_PW` defaults to the documented test password `voyagerpass123`.

The tapes use the test databases on loopback: Neo4j `bolt://127.0.0.1:7687` (user `neo4j`), Memgraph `bolt://127.0.0.1:7688`, FalkorDB `redis://127.0.0.1:6379` (graph `demo`), Apache AGE `postgresql://postgres@127.0.0.1:5455/voyager_graph?dialect=age` (graph `demo`), and PostgreSQL 19 `postgresql://postgres@127.0.0.1:5456/voyager_graph` (property graph `demo`).

Each tape's hidden setup resolves `${VOYAGER_BIN:-target/debug/voyager}` to an absolute directory, puts it first on `PATH`, and exports `VOYAGER_PW`, `TMPDIR=target/gifs/tmp` and its own `XDG_DATA_HOME=target/gifs/state/<name>`, so the recorded commands all read `voyager ...`, recording is deterministic and no history files land in the project. Tapes expect to be run with the repository root as the working directory; `just gifs` does that. To record one tape manually from the repository root:

```bash
cargo build -p voyager-cli
vhs crates/voyager-cli/docs/tapes/shell-datatypes.tape
```

The tapes use `GeistMono Nerd Font Mono`, Catppuccin Mocha, recorded at 2x (font size 30, 2400 px wide, narrow 1520 px for the expanded and width-fitting demonstrations) so the GIFs stay crisp when GitHub scales them down, 20 fps (lower frame rates for the long expanded, transactions and formats/export demonstrations), and heights fitted to their content.

## Fixtures

The demo data uses plain names: Neo4j and Cypher labels `Person`, `Company`, `Path`, temporary labels `TempNote`, `TempTx`, `Blocked`, relationship types `KNOWS`, `WORKS_AT`, `STEP`, index `person_name`, and graphs/property graphs named `demo`. The PostgreSQL tables are `person`, `company` and `knows`.

`tapes/gallery_fixtures.py seed` first checks every engine read-only. If a label, relationship type, table or graph the fixtures use is absent or contains only the exact demo records it proceeds; if any foreign data, extra label, foreign row or conflicting index/graph definition exists it prints the reason and aborts without touching any database. After the check passes it removes only exact demo records, recreates the fixtures and records seed-created containers (the Neo4j index, the FalkorDB/AGE/PostgreSQL graph and the PostgreSQL tables) in `target/gifs/state/fixture-ownership.json`.

`tapes/gallery_fixtures.py cleanup` deletes only exact demo records matched by the seed's natural key list (names, emails, source/target keys and fixture properties) and drops the index, graph or tables only when ownership was recorded and the object still matches the exact demo definition or schema and contains no foreign rows. Foreign nodes, rows, labels and relationships are left untouched.

- `fixtures.cypher` / `cleanup.cypher`: Neo4j `Person`, `Company`, `KNOWS`, `WORKS_AT`, `Path`/`STEP` chain and `person_name` index.
- `fixtures-memgraph.cypher` / `cleanup-memgraph.cypher`: Memgraph `Person`, `Company`, `KNOWS` and `WORKS_AT`.
- `fixtures-falkordb.cypher` / `cleanup-falkordb.cypher`: FalkorDB graph `demo` with `Person`, `Company`, `KNOWS` and `WORKS_AT`.
- `fixtures-age.sql` / `cleanup-age.sql`: Apache AGE graph `demo` with `Person` and `KNOWS`.
- `fixtures-postgres.sql` / `cleanup-postgres.sql`: PostgreSQL 19 property graph `demo` over tables `person`, `company` and `knows`.

`tapes/sample.spec.json` is the Query Spec document used by the `compile-validate-fmt` tape.

## Packaging and image paths

The crate package excludes `docs/` (GIFs, tapes and this gallery) so the published `.crate` stays small; the files live in the repository only. The crate README links pages and embeds GIFs with relative `docs/...` paths, so they resolve on GitHub (including pull request previews before merge); the release workflow rewrites them to absolute URLs pinned to the release tag with `scripts/pin_cli_readme_links.py` for the PyPI CLI wheel, the Linux/macOS/Windows CLI release archives and the crates.io publish of `voyager-cli` (crates.io, PyPI and archives cannot resolve relative links). Pages under `docs/` use relative links to sibling pages and images.
