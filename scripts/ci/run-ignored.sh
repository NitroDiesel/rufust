#!/usr/bin/env bash
# Match the preceding workspace test build. Selecting a single package here
# changes Cargo's unified features and can rebuild the tests and dependencies.
set -euo pipefail
(( $# > 0 )) || { echo "Expected exact test names" >&2; exit 2; }
log=$(mktemp)
trap 'rm -f "$log"' EXIT
cargo test --workspace --locked --lib --bins -- \
    --ignored --exact --test-threads=1 --format pretty --color never "$@" | tee "$log"

# libtest succeeds with zero matches, including after a test rename. Check
# the prefix because provider tools can print before libtest writes "ok".
for name in "$@"; do
    grep -Fq "test $name ... " "$log" || {
        echo "Missing successful integration test: $name" >&2
        exit 1
    }
done
