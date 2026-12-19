#!/bin/sh
set -eu
cd "$(dirname "$0")/../.."

usage() {
    printf '%s\n' 'Usage: scripts/quality/check.sh [--all|--rust|--contracts|--quality|--infra] ...'
}

run() {
    hint=$1
    shift
    printf '\n> %s\n' "$*"
    "$@" || {
        status=$?
        printf 'Check failed (%s). %s\n' "$status" "$hint" >&2
        exit "$status"
    }
}

check_rust() {
    run 'Use the pinned Cargo toolchain; check missing lint inheritance or forbidden dependencies.' python3 scripts/quality/check-workspace.py
    run 'Run scripts/quality/format.sh --rust.' cargo fmt --all -- --check
    run 'Fix Clippy warnings rather than disabling rules.' cargo clippy --workspace --all-targets --locked -- -D warnings
    run 'Fix the failing behavior or test under the pinned toolchain.' cargo test --workspace --locked
}

check_contracts() {
    run 'Make the pinned SDK commit available and verify the vendored schemas against their bundles.' sh scripts/quality/check-nats-envelope.sh
    run 'Install tests/contracts/requirements.txt and fix the contract or fixture.' python3 tests/contracts/check.py
    run 'Fix the Solution Designer draft contract or fixture.' python3 -m unittest discover -s tests/contracts/solution_discovery -v
    run 'Fix the synthetic cost forecast fixture.' python3 -m unittest discover -s tests/contracts/cost_forecast -v
    run 'Fix the synthetic capacity fixture.' python3 -m unittest discover -s tests/contracts/capacity -v
}

check_quality() {
    run 'Inspect the failing isolated engineering check fixture.' python3 -m unittest discover -s tests/quality
}

check_infra() {
    run 'Install pinned actionlint and ShellCheck; fix the reported workflow line.' actionlint -shellcheck shellcheck -pyflakes ''
    run 'Fix the reported shell file; ShellCheck must be on PATH.' sh scripts/quality/check-shell.sh
    run 'Install Docker Compose v2 and fix the base/overlay model.' docker compose \
        --env-file tests/quality/compose.env -f compose.yaml -f compose.delivery.yaml config --quiet
}

[ "$#" -ne 0 ] || set -- --all
for group in "$@"; do
    case "$group" in
        --all|--rust|--contracts|--quality|--infra) ;;
        --help|-h) usage; exit 0 ;;
        *) usage >&2; exit 2 ;;
    esac
done

for group in "$@"; do
    case "$group" in
        --all) check_quality; check_contracts; check_infra; check_rust ;;
        --rust) check_rust ;;
        --contracts) check_contracts ;;
        --quality) check_quality ;;
        --infra) check_infra ;;
    esac
done
