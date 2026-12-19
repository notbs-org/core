#!/bin/sh
set -eu
cd "$(dirname "$0")/../.."

case "${1:---rust}" in
    --rust)
        if [ "$#" -gt 1 ]; then exit 2; fi
        cargo fmt --all
        ;;
    *) printf '%s\n' 'Usage: scripts/quality/format.sh [--rust]' >&2; exit 2 ;;
esac
