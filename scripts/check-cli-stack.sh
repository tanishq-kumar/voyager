#!/usr/bin/env bash
# Run the CLI with a 1 MiB main-thread stack (the default on Windows) and fail
# when any invocation aborts with a stack overflow. Every command is also run
# on the host's normal stack so a new startup crash cannot hide behind an
# expected non-zero exit code.
set -uo pipefail

bin="${VOYAGER_BIN:-${CARGO_TARGET_DIR:-target}/debug/voyager}"
if [[ ! -x "$bin" ]]; then
    echo "error: $bin is missing; run 'cargo build -p voyager-cli'" >&2
    exit 1
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
mkdir -p "$work/home" "$work/project" "$work/migrations"

failures=0
run_case() {
    local name="$1" input="$2" limit="$3"
    shift 3
    local log="$work/run.log"
    ( ulimit -s "$limit"; printf '%s' "$input" | "$bin" "$@" >"$log" 2>&1 )
    local status=$?
    if (( status >= 128 )) || grep -q 'has overflowed its stack' "$log"; then
        echo "FAIL $name at ${limit} KiB (exit $status)" >&2
        sed -n '1,5p' "$log" >&2
        failures=$((failures + 1))
        return
    fi
    printf '%s' "$status"
}

check() {
    local name="$1" input="$2"
    shift 2
    local normal limited
    normal="$(run_case "$name" "$input" 8192 "$@")"
    limited="$(run_case "$name" "$input" 1024 "$@")"
    if [[ "$normal" != "$limited" ]]; then
        echo "FAIL $name: exit $normal with an 8 MiB stack, $limited with 1 MiB" >&2
        failures=$((failures + 1))
        return
    fi
    echo "ok   $name (exit $limited)"
}

export HOME="$work/home"
export XDG_CONFIG_HOME="$work/home/.config"

check "--help" "" --help
check "--version" "" --version
check "usage error" "" compile --bogus
for command in compile validate fmt doctor introspect errors completions init config trust migrate exec explain; do
    check "$command --help" "" "$command" --help
done
check "compile query" "MATCH (n) RETURN n" compile --format json
check "validate query" "MATCH (n) RETURN n" validate --format json
check "fmt spec" '{"query":"MATCH (n) RETURN n"}' fmt --format json
check "errors list" "" errors
check "errors code" "" errors UNSUPPORTED_DIALECT
check "completions bash" "" completions bash
check "config show" "" config show --dir "$work/project" --format json
check "trust list" "" trust --list --format json
check "migrate status" "" migrate status --dir "$work/migrations" --format json
check "migrate plan" "" migrate plan --dir "$work/migrations" --dialect neo4j --format json
check "migrate lint" "" migrate lint --dir "$work/migrations" --format json
check "migrate validate" "" migrate validate --dir "$work/migrations" --format json
check "migrate apply --dry-run" "" migrate apply --dry-run --dir "$work/migrations" --dialect neo4j --format json

if (( failures > 0 )); then
    echo "error: $failures CLI stack check(s) failed" >&2
    exit 1
fi
echo "CLI stack check passed"
