#!/usr/bin/env bash
# Only PRs can opt out of builds. Missing outputs mean full CI.
set -euo pipefail

range="$1...$2"
# Count both sides of renames. Some Markdown under crates/ is a test input.
files="$(git diff --name-only --no-renames "$range")"
[[ -n "$files" ]] || exit 0
if git diff --quiet --no-renames "$range" -- ':(exclude,top,glob)*.md' ':(exclude,top)docs/'; then
  echo 'docs_only=true'
  exit 0
fi

# Use a conservative subset of release.yml's pull_request.paths. For large
# diffs GitHub can truncate the list used for path filters. Keep full builds
# then, and when a deletion or rename is the only matching change.
if (( $(wc -l <<< "$files") <= 300 )); then
  changed="$(git diff --name-only --find-renames --diff-filter=AM "$range")"
  if grep -Eq '^(apps/|crates/|packaging/|Cargo\.(toml|lock)$)' <<< "$changed"; then
    echo 'packages=true'
  fi
fi
