# ============================================================
# Voyager OGM: Automation Justfile
# ============================================================

set windows-shell := ["powershell", "-NoProfile", "-Command"]

export UV_PYTHON_INSTALL_DIR := env_var_or_default("UV_PYTHON_INSTALL_DIR", home_directory() / ".cargo/uv-python")
# RUSTC_WRAPPER is deliberately not set here, so a compile cache configured in the
# environment or in ~/.cargo/config.toml (e.g. `rustc-wrapper = "sccache"`) applies to
# every recipe. If sccache reports "Connection refused" / "Connection to server timed
# out", restart it (`sccache --stop-server`) or bypass it for one command:
# `RUSTC_WRAPPER= CARGO_BUILD_RUSTC_WRAPPER= just <recipe>`.

# Default: List available recipes
default:
    @just --list

# System diagnostic check and toolchain verification
[unix]
doctor:
    @echo "=== Voyager OGM Environment & Toolchain Diagnostics ==="
    @echo "  [OK] Rust Compiler      : $(cargo --version)"
    @echo "  [OK] Nextest Runner     : $(cargo nextest --version 2>/dev/null || echo 'not installed')"
    @echo "  [OK] sccache            : $(sccache --version 2>/dev/null || echo 'not installed')"
    @echo "  [OK] mold linker        : $(mold --version 2>/dev/null | cut -d' ' -f1-2 || echo 'not installed')"
    @echo "  [OK] Python Toolchain   : $(uv --version)"
    @echo "  [OK] TypeScript Runtime : $(if [ -d packages/typescript ]; then echo "Bun v$(bun --version)"; else echo 'skipped (packages/typescript absent)'; fi)"
    @echo ""
    @echo "=== Auditing Dialect & Vendor TCK Suites ==="
    @uv run python test_data/tck/verify_tck.py
    @echo "\n[PASS] All environment checks completed successfully!"

[windows]
doctor:
    @Write-Host "=== Voyager OGM Environment & Toolchain Diagnostics ===" -ForegroundColor Cyan
    @Write-Host "  [OK] Rust Compiler      : $(cargo --version)"
    @Write-Host "  [OK] Nextest Runner     : cargo-nextest $( (cargo nextest --version)[0].Split(' ')[1] )"
    @Write-Host "  [OK] sccache            : $( (sccache --version).Trim() )"
    @Write-Host "  [OK] Python Toolchain   : $(uv --version)"
    @Write-Host "  [OK] TypeScript Runtime : $(if (Test-Path packages/typescript) { "Bun v$((bun --version).Trim())" } else { 'skipped (packages/typescript absent)' })"
    @Write-Host ""
    @Write-Host "=== Auditing Dialect & Vendor TCK Suites ===" -ForegroundColor Cyan
    @uv run python test_data/tck/verify_tck.py
    @Write-Host "`n[PASS] All environment checks completed successfully!" -ForegroundColor Green

# Setup development dependencies across Rust, Python, and TypeScript
[unix]
setup:
    @echo "=== Setting up Python virtual environment ==="
    @uv sync --all-extras
    @echo "=== Setting up TypeScript workspace ==="
    @if [ -d packages/typescript ]; then bun install; else echo "[SKIP] packages/typescript not present; skipping bun install."; fi
    @echo "=== Fetching official conformance repositories ==="
    @uv run python scripts/fetch_conformance.py
    @echo "[PASS] Environment setup complete!"

[windows]
setup:
    @Write-Host "=== Setting up Python virtual environment ==="
    @uv sync --all-extras
    @Write-Host "=== Setting up TypeScript workspace ==="
    @if (Test-Path packages/typescript) { bun install } else { Write-Host "[SKIP] packages/typescript not present; skipping bun install." }
    @Write-Host "=== Fetching official conformance repositories ==="
    @uv run python scripts/fetch_conformance.py
    @Write-Host "[PASS] Environment setup complete!" -ForegroundColor Green

# Fetch or update official vendor conformance repositories (Apache AGE, FalkorDB)
fetch-conformance:
    @uv run python scripts/fetch_conformance.py

# Run official FalkorDB conformance test suite
test-falkordb-official:
    uv run cargo test -p voyager-drivers --test official_falkordb_tests -- --nocapture

# Fast type/borrow check of the whole workspace (no codegen, no linking)
check:
    cargo check --workspace --all-targets

# Check every supported Cargo feature combination with clippy (warnings are errors)
check-features:
    cargo clippy -p voyager-lex --no-default-features -- -D warnings
    cargo clippy -p voyager-lex --no-default-features --features alloc -- -D warnings
    cargo clippy -p voyager-lex -- -D warnings
    cargo clippy -p voyager-ogm --no-default-features -- -D warnings
    cargo clippy -p voyager-ogm --no-default-features --features serde -- -D warnings
    cargo clippy -p voyager-ogm --no-default-features --features config -- -D warnings
    cargo clippy -p voyager-ogm --no-default-features --features migrations -- -D warnings
    cargo clippy -p voyager-ogm --no-default-features --features arrow -- -D warnings
    cargo clippy -p voyager-ogm -- -D warnings
    cargo clippy -p voyager-ogm --no-default-features --all-targets -- -D warnings
    cargo clippy -p voyager-ogm --no-default-features --features serde --all-targets -- -D warnings
    cargo clippy -p voyager-ogm --no-default-features --features config --all-targets -- -D warnings
    cargo clippy -p voyager-ogm --no-default-features --features migrations --all-targets -- -D warnings
    cargo clippy -p voyager-ogm --no-default-features --features arrow --all-targets -- -D warnings
    cargo clippy -p voyager-drivers --no-default-features -- -D warnings
    cargo clippy -p voyager-drivers --no-default-features --features testkit -- -D warnings
    cargo clippy -p voyager-drivers --no-default-features --features bolt -- -D warnings
    cargo clippy -p voyager-drivers --no-default-features --features postgres -- -D warnings
    cargo clippy -p voyager-drivers --no-default-features --features redis -- -D warnings
    cargo clippy -p voyager-drivers --no-default-features --features arrow -- -D warnings
    cargo clippy -p voyager-drivers --no-default-features --features tls -- -D warnings
    cargo clippy -p voyager-drivers --no-default-features --features bolt,tls -- -D warnings
    cargo clippy -p voyager-drivers --no-default-features --features bolt,postgres,redis,arrow -- -D warnings
    cargo clippy -p voyager-drivers --no-default-features --all-targets -- -D warnings
    cargo clippy -p voyager-drivers --no-default-features --features bolt --all-targets -- -D warnings
    cargo clippy -p voyager-drivers --no-default-features --features postgres --all-targets -- -D warnings
    cargo clippy -p voyager-drivers --no-default-features --features redis --all-targets -- -D warnings
    cargo clippy -p voyager-drivers --no-default-features --features tls --all-targets -- -D warnings
    cargo clippy -p voyager-drivers --no-default-features --features testkit --all-targets -- -D warnings
    cargo clippy -p voyager-cli --no-default-features --features bolt,postgres,redis -- -D warnings
    cargo clippy -p voyager-cli --no-default-features --all-targets -- -D warnings
    cargo clippy -p voyager-cli --no-default-features --features shell --all-targets -- -D warnings
    cargo clippy -p voyager-cli --no-default-features --features bolt,postgres,redis --all-targets -- -D warnings
    cargo clippy -p voyager-drivers -- -D warnings
    cargo clippy -p voyager-drivers --all-features -- -D warnings
    cargo test -p voyager-drivers --no-default-features --features bolt,postgres,redis,arrow --test tls_tests

# Rebuild only the Python native extension into the venv (inner dev loop)
dev:
    uv run maturin develop

# Build all Rust workspace members and Python native extension
build:
    uv run cargo build --workspace --all-targets
    uv run maturin develop

# Build release binaries
build-release:
    uv run cargo build --workspace --release

# Run all test suites across Rust (via cargo-nextest and doctests), Python, and TypeScript
test: test-rust test-doc test-python test-ts

# Run Rust unit and integration tests with cargo-nextest
test-rust:
    uv run cargo nextest run --workspace --all-targets

# Verify every CLI subcommand starts with a Windows-sized 1 MiB main-thread stack
[unix]
cli-stack-check:
    cargo build -p voyager-cli
    bash scripts/check-cli-stack.sh

# Run Rust doctests, including the crate README examples
test-doc:
    uv run cargo test --doc --workspace

# Check rustdoc builds with warnings denied for every published crate (all features and no default features)
doc-check:
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps -p voyager-lex --all-features
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps -p voyager-lex --no-default-features
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps -p voyager-ogm --all-features
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps -p voyager-ogm --no-default-features
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps -p voyager-drivers --all-features
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps -p voyager-drivers --no-default-features
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps -p voyager-cli --all-features
    RUSTDOCFLAGS="-D warnings" cargo doc --no-deps -p voyager-cli --no-default-features

# Run snapshot tests with cargo-insta
test-snapshot:
    uv run cargo insta test --workspace

# Run Python SDK tests with pytest (skipping slow live container integration tests)
test-python:
    uv run --no-sync pytest -m "not live"

# Run the package docstring examples offline (examples needing a live database are skipped)
doctest-python uv_args="--no-sync":
    uv run {{uv_args}} pytest packages/python/tests/test_docstring_examples.py -v

# Validate the Query Spec v1 JSON Schema and its reference vectors
spec-check:
    uv run --no-sync pytest packages/python/tests/test_spec_vectors.py -v

# Run Query Spec conformance corpus compile checks and fixture validation
corpus:
    uv run --no-sync pytest packages/python/tests/test_spec_corpus.py packages/python/tests/test_spec_corpus_fixtures.py -v

# Rewrite expected files in spec/corpus from the current compiler for supported and known-diff targets
corpus-update:
    uv run python scripts/update_corpus.py
    git diff --stat spec/corpus

# Run the live corpus checks on one engine (neo4j, memgraph, falkordb, age, pg19) or all engines,
# through one lane (official, bridge, native) or all lanes
corpus-live engine="." lane="official":
    uv run --no-sync python scripts/run_corpus_live.py {{engine}} {{lane}}

# Remove leftover __corpus_254 markers, graphs, and corpus schemas on shared live engines safely
corpus-clean engine="all":
    uv run --no-sync python scripts/run_corpus_live.py --clean {{engine}}

# Record rows.json for one or more scenarios from the reference engine (Neo4j); all scenarios when omitted
corpus-record-rows *scenario:
    uv run python scripts/record_corpus_rows.py {{scenario}}

# Run live differential value conformance tests on one engine (neo4j, memgraph, falkordb, age, pg19, duckdb) or all engines
values-live *args:
    uv run --no-sync python scripts/run_values_live.py {{args}}

# Run Relate embedded database integration tests
test-relate:
    uv run --no-sync pytest packages/python/tests/test_relate_compatibility.py -v

# Run the differential statement-classification harness across Rust, CLI, driver, and Python surfaces
governance-diff *args:
    uv run --no-sync python scripts/diff_governance_verdicts.py compare --expected-deltas test_data/governance_corpus/expected_deltas.json {{args}}

# Run TypeScript SDK tests with bun test (skipped when the TypeScript package is not present)
[unix]
test-ts:
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ ! -d packages/typescript ]]; then
        echo "[SKIP] packages/typescript not present; no TypeScript tests to run."
        exit 0
    fi
    bun test packages/typescript

# Run TypeScript SDK tests with bun test (skipped when the TypeScript package is not present)
[windows]
test-ts:
    if (Test-Path packages/typescript) { bun test packages/typescript } else { Write-Host "[SKIP] packages/typescript not present; no TypeScript tests to run." }

# Format code across Rust and Python
fmt:
    cargo fmt --all
    uv run --no-sync ruff format .

# Check formatting without modifying files
fmt-check:
    cargo fmt --all -- --check
    uv run --no-sync ruff format --check .

# Validate CHANGELOG.md conformance with Keep a Changelog 1.1.0
changelog-check:
    uv run python scripts/check_changelog.py --format

# Rewrite the CLI README docs/ links to tag-pinned absolute URLs in a scratch copy
# Usage: just pin-cli-readme-links v0.6.0 [owner/repo]
pin-cli-readme-links tag repo="tanishq-kumar/voyager":
    uv run --no-sync python scripts/pin_cli_readme_links.py --repo {{repo}} --tag {{tag}} --output target/cli-readme-preview/README.md

# Regenerate Rust and Python diagnostic code tables from spec/diagnostics/registry.toml
diagnostics-gen:
    uv run --no-sync python scripts/generate_diagnostics.py

# Validate spec/diagnostics/registry.toml against generated tables and call sites
diagnostics-check:
    uv run --no-sync python scripts/check_diagnostics.py

# Lint code across Rust and Python
lint:
    cargo clippy --workspace --all-targets -- -D warnings
    uv run --no-sync ruff check .

# Report panic-prone code (unwrap/expect/panic/indexing) outside tests. Informational, not a gate.
lint-strict:
    cargo clippy --workspace --all-targets -- -W clippy::unwrap_used -W clippy::expect_used -W clippy::panic -W clippy::indexing_slicing

# Supply-chain checks: security advisories, licenses, banned/duplicate crates, sources (cargo install --locked cargo-deny)
deny:
    cargo deny check

# Detect unused dependencies in Cargo.toml files (cargo install --locked cargo-machete)
machete:
    cargo machete

# Vulnerability scan of every lockfile: Rust (Cargo.lock), Python (uv.lock), TypeScript (bun.lock).
# Lockfiles are listed explicitly so the scan never depends on .gitignore; bun.lock is scanned only when present.
# Accepted findings live in osv-scanner.toml.
audit:
    osv-scanner scan source --config=osv-scanner.toml -L Cargo.lock -L uv.lock {{ if path_exists("bun.lock") == "true" { "-L bun.lock" } else { "" } }}

# Live clippy while YOU edit (bacon). Uses its own target dir so it never fights agents or `just` for the cargo build lock.
watch job="clippy":
    CARGO_TARGET_DIR=target/bacon bacon {{job}}

# Static type checking across Python using Astral ty and Mypy (PEP 561 / PEP 681)
typecheck:
    uv run --no-sync ty check packages/python
    uv run --no-sync mypy packages/python/voyager_ogm
    uv run --no-sync python scripts/check_types.py

# Full Continuous Integration (CI) verification suite
ci: fmt-check lint diagnostics-check deny machete audit test
    @echo "[PASS] Full CI verification passed with 0 errors!"

# The branch may be based on main (normal minor/major release) or on release/X.Y (patch release).
# The base is detected from the branch's upstream remote-tracking ref, then from the closest
# `git merge-base` among origin/main and origin/release/*. Pass `base=main` or `base=release/X.Y`
# as the second argument when that detection is ambiguous.
#
# Release step 1 (on a branch based on main or release/X.Y): run CI, bump the version, update lockfiles, cut the changelog, commit.
[unix]
release-prepare version base="":
    #!/usr/bin/env bash
    set -euo pipefail
    branch=$(git rev-parse --abbrev-ref HEAD)
    if [[ "$branch" == "main" ]]; then
        echo "Error: main is protected; run release-prepare on a release branch (e.g. chore/release-{{version}})." >&2
        exit 1
    fi
    if [[ -n "$(git status --porcelain)" ]]; then
        echo "Error: Working directory is not clean. Commit or stash changes before releasing." >&2
        exit 1
    fi
    if git rev-parse -q --verify "refs/tags/v{{version}}" >/dev/null; then
        echo "Error: tag v{{version}} already exists." >&2
        exit 1
    fi

    current_version=$(python3 -c "import pathlib, tomllib; print(tomllib.loads(pathlib.Path('Cargo.toml').read_text(encoding='utf-8'))['workspace']['package']['version'])")
    if ! python3 - "$current_version" "{{version}}" <<'PY'
    import re
    import sys


    def parse(version):
        match = re.fullmatch(
            r"(?P<major>0|[1-9][0-9]*)\.(?P<minor>0|[1-9][0-9]*)\.(?P<patch>0|[1-9][0-9]*)"
            r"(?:-(?P<pre>[0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?",
            version,
        )
        if match is None:
            raise SystemExit(f"invalid SemVer version: {version}")
        core = (int(match["major"]), int(match["minor"]), int(match["patch"]))
        pre = match["pre"]
        if pre is None:
            return core + ((1, ()),)
        identifiers = []
        for identifier in pre.split("."):
            if identifier.isdigit():
                identifiers.append((0, int(identifier)))
            else:
                identifiers.append((1, identifier))
        return core + ((0, tuple(identifiers)),)


    current, target = sys.argv[1], sys.argv[2]
    if parse(target) <= parse(current):
        raise SystemExit(f"target version {target} is not greater than current version {current}")
    PY
    then
        echo "Error: target version '{{version}}' must be greater than the current workspace version '$current_version'." >&2
        exit 1
    fi

    base_branch=""
    if [[ -n "{{base}}" ]]; then
        base_branch="{{base}}"
        # Accept both `just release-prepare 0.5.0 release/0.4` and the
        # self-documenting `just release-prepare 0.5.0 base=release/0.4`.
        base_branch="${base_branch#base=}"
        case "$base_branch" in
            main) ;;
            release/[0-9]*.[0-9]*) ;;
            *)
                echo "Error: base must be 'main' or 'release/X.Y' (got '{{base}}')." >&2
                exit 1
                ;;
        esac
    else
        # 1. An upstream remote-tracking branch is the most specific signal: a branch
        #    created with `git switch -c chore/release-0.4.1 origin/release/0.4`
        #    tracks origin/release/0.4.
        upstream=$(git rev-parse --abbrev-ref --symbolic-full-name '@{upstream}' 2>/dev/null || true)
        case "$upstream" in
            origin/main) base_branch="main" ;;
            origin/release/*) base_branch="${upstream#origin/}" ;;
        esac

        # 2. Otherwise choose the candidate base whose merge-base with HEAD is closest
        #    to HEAD (fewest commits only on this branch). The merge-base with the line
        #    the branch was actually cut from is newer than the one shared with the
        #    other line.
        if [[ -z "$base_branch" ]]; then
            candidates=()
            if git rev-parse -q --verify refs/remotes/origin/main >/dev/null; then
                candidates+=("main|refs/remotes/origin/main")
            fi
            while IFS= read -r ref; do
                [[ -n "$ref" ]] && candidates+=("${ref#refs/remotes/origin/}|${ref}")
            done < <(git for-each-ref --format='%(refname)' 'refs/remotes/origin/release/*')

            if [[ ${#candidates[@]} -eq 0 ]]; then
                echo "Error: cannot detect a base branch: no origin/main or origin/release/* refs." >&2
                echo "Run 'git fetch origin' and retry, or pass base=main|release/X.Y." >&2
                exit 1
            fi

            best_name=""
            best_distance=""
            ambiguous=false
            for candidate in "${candidates[@]}"; do
                name="${candidate%%|*}"
                ref="${candidate#*|}"
                merge_base=$(git merge-base HEAD "$ref" 2>/dev/null || true)
                [[ -n "$merge_base" ]] || continue
                distance=$(git rev-list --count "$merge_base..HEAD")
                if [[ -z "$best_distance" || "$distance" -lt "$best_distance" ]]; then
                    best_name="$name"
                    best_distance="$distance"
                    ambiguous=false
                elif [[ "$distance" -eq "$best_distance" && "$name" != "$best_name" ]]; then
                    ambiguous=true
                fi
            done

            if [[ -z "$best_name" ]]; then
                echo "Error: cannot find a merge-base with origin/main or origin/release/*." >&2
                echo "Run 'git fetch origin' and retry, or pass base=main|release/X.Y." >&2
                exit 1
            fi
            if [[ "$ambiguous" == true ]]; then
                echo "Error: the release base is ambiguous (merge-base distance ties)." >&2
                echo "Pass it explicitly: just release-prepare {{version}} base=main|release/X.Y" >&2
                exit 1
            fi
            base_branch="$best_name"
        fi
    fi

    echo "Release base: $base_branch"
    if [[ "$base_branch" == release/* ]]; then
        if ! python3 - "$base_branch" "{{version}}" <<'PY'
    import re
    import sys

    base, version = sys.argv[1], sys.argv[2]
    line = base.removeprefix("release/")
    if not re.fullmatch(r"[0-9]+\.[0-9]+", line):
        raise SystemExit(f"invalid release branch '{base}' (expected release/X.Y)")
    if not re.fullmatch(re.escape(line) + r"\.[0-9]+", version):
        raise SystemExit(f"'{version}' is not a patch release on {base} (expected {line}.N)")
    PY
        then
            echo "Error: branch '$branch' is based on '$base_branch', which only accepts patch releases in the form ${base_branch#release/}.N; '{{version}}' is not." >&2
            exit 1
        fi
    fi

    echo "=== Running Full CI Suite ==="
    just ci
    echo "=== Updating Version to {{version}} in Cargo.toml and pyproject.toml ==="
    python3 -c "import pathlib, tomllib; p = pathlib.Path('Cargo.toml'); text = p.read_text(encoding='utf-8'); old = tomllib.loads(text)['workspace']['package']['version']; needle = 'version = \"' + old + '\"'; n = text.count(needle); assert n >= 1, 'workspace version not found'; p.write_text(text.replace(needle, 'version = \"{{version}}\"'), encoding='utf-8'); print(f'Bumped {old} -> {{version}} in {n} places (workspace package + internal path deps)')"
    python3 scripts/check_version_sync.py --update
    echo "=== Updating Lockfiles ==="
    cargo update -w
    uv lock
    echo "=== Cutting CHANGELOG.md Section ==="
    python3 scripts/check_changelog.py --release "{{version}}" "$(date +%Y-%m-%d)"
    echo "=== Creating Release Commit ==="
    git add Cargo.toml Cargo.lock pyproject.toml uv.lock CHANGELOG.md
    git commit -m "chore(release): v{{version}}"
    echo ""
    echo "Release commit for v{{version}} created on '$branch' (base: $base_branch)."
    if [[ "$base_branch" == "main" ]]; then
        echo "Next: push the branch, open a PR to main with labels full-ci and skip-changelog, merge it, then run 'just release-tag {{version}}' on main."
    else
        echo "Next: push the branch, open a PR to $base_branch with labels full-ci and skip-changelog, merge it, then run 'just release-tag {{version}}' on $base_branch."
    fi

# Release step 2 (on main or release/X.Y, after the release PR is merged): verify the release and create the annotated tag
[unix]
release-tag version:
    #!/usr/bin/env bash
    set -euo pipefail
    branch=$(git rev-parse --abbrev-ref HEAD)
    case "$branch" in
        main) ;;
        release/*)
            if ! python3 - "$branch" "{{version}}" <<'PY'
    import re
    import sys

    branch, version = sys.argv[1], sys.argv[2]
    line = branch.removeprefix("release/")
    if not re.fullmatch(r"[0-9]+\.[0-9]+", line):
        raise SystemExit(f"invalid release branch '{branch}' (expected release/X.Y)")
    if not re.fullmatch(re.escape(line) + r"\.[0-9]+", version):
        raise SystemExit(f"'{version}' is not a patch release on {branch} (expected {line}.N)")
    PY
            then
                echo "Error: '$branch' only accepts patch tags in the form ${branch#release/}.N; '{{version}}' is not." >&2
                exit 1
            fi
            ;;
        *)
            echo "Error: tag releases from 'main' or a 'release/X.Y' branch (currently on '$branch')." >&2
            exit 1
            ;;
    esac
    if [[ -n "$(git status --porcelain --untracked-files=no)" ]]; then
        echo "Error: tracked files have local changes." >&2
        exit 1
    fi
    git fetch -q origin "$branch"
    if [[ "$(git rev-parse HEAD)" != "$(git rev-parse "origin/$branch")" ]]; then
        echo "Error: local $branch is not at origin/$branch; pull first." >&2
        exit 1
    fi
    cargo_version=$(python3 -c "import pathlib, tomllib; print(tomllib.loads(pathlib.Path('Cargo.toml').read_text(encoding='utf-8'))['workspace']['package']['version'])")
    if [[ "$cargo_version" != "{{version}}" ]]; then
        echo "Error: Cargo.toml version is '$cargo_version', expected '{{version}}' (is the release PR merged?)." >&2
        exit 1
    fi
    if [[ -z "$(python3 scripts/check_changelog.py --extract '{{version}}')" ]]; then
        echo "Error: CHANGELOG.md has no [{{version}}] section." >&2
        exit 1
    fi
    if git rev-parse -q --verify "refs/tags/v{{version}}" >/dev/null; then
        echo "Error: tag v{{version}} already exists." >&2
        exit 1
    fi
    git tag -a "v{{version}}" -m "Release v{{version}}"
    echo "Created annotated tag v{{version}} on $(git rev-parse --short HEAD) ($branch)."
    echo "To publish, run:"
    echo "    git push origin v{{version}}"

# Print (does not run) the commands to cut the release/X.Y maintenance branch from tag vX.Y.0
[unix]
release-branch line:
    #!/usr/bin/env bash
    set -euo pipefail
    if [[ ! "{{line}}" =~ ^[0-9]+\.[0-9]+$ ]]; then
        echo "Error: expected X.Y (for example 0.4), got '{{line}}'." >&2
        exit 1
    fi
    cat <<EOF
    # Cut the maintenance branch for the {{line}} line (run these yourself):
    git fetch origin --tags
    git switch -c release/{{line}} v{{line}}.0
    git push -u origin release/{{line}}
    EOF

# Pre-commit hook recipe (formatting, linting, and type checking)
pre-commit: fmt-check lint typecheck
    @echo "[PASS] Pre-commit checks passed cleanly!"

# Pre-push hook recipe (fast, side-effect-free formatting, linting, and type checks)
pre-push: fmt-check lint typecheck
    @echo "[PASS] Pre-push checks passed cleanly!"

# Run Rust micro-benchmarks
bench:
    uv run cargo bench --workspace

# Run Python PyCapsule & hydration benchmarks (collects bench_*.py explicitly)
bench-python:
    uv run --no-sync pytest packages/python/benches/ --benchmark-only -o python_files="bench_*.py"

# Run head-to-head OGM comparison benchmark against Neomodel and Pydantic v2
bench-ogm:
    uv run python packages/python/benches/bench_head_to_head.py

# Re-generate vector SVG benchmark charts for benchmarks/README.md
bench-charts:
    uv run python scripts/generate_benchmark_charts.py

# Record the CLI GIF gallery from the reproducible VHS tapes (requires vhs and ttyd on PATH)
[unix]
gifs:
    #!/usr/bin/env bash
    set -euo pipefail
    if ! command -v vhs >/dev/null 2>&1; then
        echo "error: vhs is required to record the GIF gallery." >&2
        echo "Install vhs from https://github.com/charmbracelet/vhs#installation (for example: go install github.com/charmbracelet/vhs@latest) and put it on PATH." >&2
        exit 1
    fi
    if ! command -v ttyd >/dev/null 2>&1; then
        echo "error: ttyd is required by vhs to record the GIF gallery." >&2
        echo "Install ttyd from https://github.com/tsl0922/ttyd#installation (for example: apt install ttyd or brew install ttyd) and put it on PATH." >&2
        exit 1
    fi
    cargo build -p voyager-cli
    export VOYAGER_BIN="${VOYAGER_BIN:-target/debug/voyager}"
    export VOYAGER_PW="${VOYAGER_PW:-voyagerpass123}"
    export TMPDIR="$PWD/target/gifs/tmp"
    rm -rf target/gifs/tmp target/gifs/state target/gifs/out
    mkdir -p "$TMPDIR" target/gifs/state target/gifs/out
    tapes_dir=crates/voyager-cli/docs/tapes
    python3 "$tapes_dir/gallery_fixtures.py" seed
    trap 'python3 "$tapes_dir/gallery_fixtures.py" cleanup >/dev/null 2>&1 || true' EXIT
    count=0
    for tape in "$tapes_dir"/*.tape; do
        echo "Recording $tape"
        vhs "$tape"
        gif="crates/voyager-cli/docs/gifs/$(basename "$tape" .tape).gif"
        if command -v gifsicle >/dev/null 2>&1; then
            gifsicle -O3 "$gif" -o "$TMPDIR/gifsicle.gif"
            mv "$TMPDIR/gifsicle.gif" "$gif"
        fi
        count=$((count + 1))
    done
    python3 "$tapes_dir/gallery_fixtures.py" cleanup
    trap - EXIT
    echo "[PASS] Recorded $count GIFs into crates/voyager-cli/docs/gifs/"

# Run complete benchmark suite, save JSON snapshot, and re-generate charts
bench-all name="":
    uv run cargo bench --workspace
    uv run python scripts/save_benchmarks.py {{name}}
    uv run python scripts/generate_benchmark_charts.py

# Run Python & Rust hydration/compilation benchmarks and dynamically save CSV summary
bench-save name="":
    uv run python scripts/save_benchmarks.py {{name}}

# Benchmark Python result paths across engines, lanes, shapes, and row counts
# Each run uses its own zz_b640_ suffix; pass --cleanup-stale to remove every zz_b640_ fixture
# (only when no other run is active, because it also removes that run's fixtures).
bench-results *args:
    uv run --no-sync python benchmarks/result_paths_benchmark.py {{args}}

# Full reset of target/ (dependencies are restored cheaply from the sccache cache)
clean:
    cargo clean

# Show sccache hit/miss statistics and cache size
cache-stats:
    sccache --show-stats

# Remove packaging leftovers only; keeps incremental + dependency caches (use `just clean` for a full reset)
[unix]
prune:
    @rm -rf target/wheels target/tmp && echo "[OK] Removed target/wheels and target/tmp"
    @du -sh target 2>/dev/null || true
    @echo "[PASS] Pruned. Incremental cache kept, so the next build stays incremental."

[windows]
prune:
    @if (Test-Path target/wheels) { Remove-Item -Recurse -Force target/wheels }
    @if (Test-Path target/tmp) { Remove-Item -Recurse -Force target/tmp }
    @Write-Host "[PASS] Pruned. Incremental cache kept, so the next build stays incremental." -ForegroundColor Green

# Alias for prune
prune-debug: prune


# Run all Rust code examples (offline / no database needed)
examples-rust:
    cargo run -p voyager-ogm --example 01_step_by_step_chaining
    cargo run -p voyager-ogm --example 02_semantic_shortcuts
    cargo run -p voyager-ogm --example 03_single_call_pattern
    cargo run -p voyager-ogm --example 04_expression_tree_builder
    cargo run -p voyager-ogm --example 05_direct_arena_allocation
    cargo run -p voyager-ogm --example 06_ast_optimizer_constant_folding
    cargo run -p voyager-ogm --example 07_explain_and_profile_queries
    cargo run -p voyager-ogm --example 08_schema_ddl_and_indexes
    cargo run -p voyager-ogm --example 09_mutation_builder
    cargo run -p voyager-ogm --example 10_bulk_ingest_compilation
    cargo run -p voyager-ogm --example 11_transactions_and_unit_of_work
    cargo run -p voyager-ogm --example 12_vector_and_fulltext_search

# Run all Python code examples (Beginner to Advanced, offline / no database needed)
examples-python:
    uv run --no-sync python examples/python/01_hello_graph.py
    uv run --no-sync python examples/python/02_minimal_type_annotations.py
    uv run --no-sync python examples/python/03_custom_labels_and_constraints.py
    uv run --no-sync python examples/python/04_relationships_and_traversals.py
    uv run --no-sync python examples/python/05_oop_class_inheritance.py
    uv run --no-sync python examples/python/06_multihop_aggregations.py
    uv run --no-sync python examples/python/07_mutation_dsl.py
    uv run --no-sync python examples/python/08_multi_dialect_compilation.py
    uv run --no-sync python examples/python/09_enterprise_dialects.py
    uv run --no-sync python examples/python/10_query_optimizer_constant_folding.py
    uv run --no-sync python examples/python/11_query_profiling_and_explain.py
    uv run --no-sync python examples/python/12_vector_and_fulltext_search.py
    uv run --no-sync python examples/python/13_schema_ddl_and_indexes.py
    uv run --no-sync python examples/python/14_schema_validation.py
    uv run --no-sync python examples/python/15_topology_extraction.py
    uv run --no-sync python examples/python/16_spec_interchange.py
    uv run --no-sync python examples/python/17_database_bridges.py
    uv run --no-sync python examples/python/18_transactions_and_identity_map.py
    uv run --no-sync python examples/python/19_bulk_ingestion.py
    uv run --no-sync python examples/python/20_embedded_relate_bridge.py
    uv run --no-sync python examples/python/21_data_science_polars_streaming.py
    uv run --no-sync python examples/python/22_async_and_hybrid_sessions.py
    uv run --no-sync python examples/python/23_sqlalchemy_hybrid_bridge.py
    uv run --no-sync python examples/python/24_sqlalchemy_graph_table.py
    uv run --no-sync python examples/python/25_networkx_analytics.py
    uv run --no-sync python examples/python/26_query_path_visualization.py
    uv run --no-sync python examples/python/27_marimo_graphrag_demo.py
    uv run --no-sync python examples/python/29_native_rust_builder.py
    uv run --no-sync python examples/python/32_declarative_relationship_navigation.py
    uv run --no-sync python examples/python/33_result_streaming.py

# Run live code examples (requires running database containers via `just up` or Compose runner)
examples-live:
    uv run python examples/python/30_live_neo4j_execution.py
    uv run python examples/python/31_live_multi_engine_execution.py
    uv run cargo run -p voyager-drivers --example live_explain_and_profile
    uv run cargo run -p voyager-drivers --example live_connect_and_query

# Run all code examples across Rust and Python (offline)
examples: examples-rust examples-python

# Generate synthetic scale datasets for hydration benchmarks
generate-bench-data nodes="100000" edges="500000" out="test_data/bench_100k":
    uv run python test_data/generator/generate_bench_dataset.py --nodes {{nodes}} --edges {{edges}} --output-dir {{out}}

# Start local graph database containers (all, or named ones: `just up neo4j`). Pinned tags fall back to :latest.
[unix]
up *services:
    #!/usr/bin/env bash
    set -uo pipefail
    pull_or_latest() { # VAR repo pinned
        if podman pull -q "docker.io/$2:$3" >/dev/null 2>&1; then export "$1=$3"
        else echo "[WARN] $2:$3 failed to pull, falling back to :latest"; export "$1=latest"; fi
    }
    want() { [ -z "{{services}}" ] || [[ " {{services}} " == *" $1 "* ]]; }
    want memgraph   && pull_or_latest MEMGRAPH_TAG memgraph/memgraph-mage 3.14.0
    want apache-age && pull_or_latest AGE_TAG apache/age release_PG18_1.8.0
    want falkordb   && pull_or_latest FALKORDB_TAG falkordb/falkordb 6.0.4
    podman compose -f containers/compose.yaml up -d {{services}}

[windows]
up *services:
    podman compose -f containers/compose.yaml up -d {{services}}

# Stop and tear down local graph database containers
down:
    podman compose -f containers/compose.yaml down

# Run live database integration tests against real running databases
test-live:
    uv run pytest -m live packages/python/tests/test_live_database_bridge.py packages/python/tests/test_real_world_scenarios.py packages/python/tests/test_live_placeholder_lexical_parity.py -v

# Run the embedded DuckDB/DuckPGQ lexical parity tests (no database server needed)
# Pass `uv_args` to select an interpreter, e.g. `just test-live-duckdb "--python 3.12"`.
[unix]
test-live-duckdb uv_args="--no-sync":
    VOYAGER_LIVE_REQUIRED=1 uv run {{uv_args}} pytest -m live packages/python/tests/test_live_placeholder_lexical_parity.py -k "duckdb or duckpgq" -v

[windows]
test-live-duckdb uv_args="--no-sync":
    $env:VOYAGER_LIVE_REQUIRED='1'; uv run {{uv_args}} pytest -m live packages/python/tests/test_live_placeholder_lexical_parity.py -k "duckdb or duckpgq" -v

# Run live schema migration test suites (Rust + Python) with VOYAGER_LIVE_REQUIRED=1
[unix]
live-migrations:
    VOYAGER_LIVE_REQUIRED=1 cargo nextest run -p voyager-cli --test live_migrate
    VOYAGER_LIVE_REQUIRED=1 uv run --no-sync pytest -m live packages/python/tests/test_live_migrations.py -v

[windows]
live-migrations:
    $env:VOYAGER_LIVE_REQUIRED='1'; cargo nextest run -p voyager-cli --test live_migrate; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }; uv run --no-sync pytest -m live packages/python/tests/test_live_migrations.py -v

# Run openCypher TCK conformance test suite
test-tck:
    uv run pytest packages/python/tests/test_tck_conformance.py -v

# Run ISO GQL (ISO/IEC 39075:2024) conformance test suite
test-gql:
    uv run pytest packages/python/tests/test_gql_conformance.py -v

# Run SQL:2023 PGQ and DuckPGQ conformance test suite
test-pgq:
    uv run pytest packages/python/tests/test_pgq_conformance.py -v

# Run Apache AGE (PostgreSQL Embedded Cypher) conformance test suite
test-age:
    uv run pytest packages/python/tests/test_age_conformance.py -v

# Run Multi-Engine Live Matrix integration tests (Neo4j, Memgraph, Apache AGE, DuckDB)
test-matrix:
    uv run pytest -m live packages/python/tests/test_live_matrix.py -v

# Launch Voyex Manager developer portal & orchestrator
manager:
    cd ../voyex-manager && uv run python launch.py
