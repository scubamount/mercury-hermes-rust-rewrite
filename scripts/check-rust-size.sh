#!/usr/bin/env bash
# A Rust source file stays under 2,000 lines: a change that takes a file over the limit, or adds one
# already over it, fails. The files already over it when this check arrived get a warning when they
# grow instead, so open pull requests keep passing; split one (a module folder, one file per topic)
# when you next add to it. Vendored crates keep their upstream layout and are not checked.
#
# Usage: scripts/check-rust-size.sh <base-commit> [head-commit]
set -euo pipefail
base=${1:?base commit}
head=${2:-HEAD}
limit=2000

problems=()
while IFS= read -r path; do
  [[ "$path" == *.rs && "$path" != vendor/* ]] || continue
  now=$(git show "$head:$path" | wc -l | tr -d ' ')
  (( now > limit )) || continue
  # A new file has no base version: it counts as 0 lines before.
  before=$({ git show "$base:$path" 2>/dev/null || true; } | wc -l | tr -d ' ')
  if (( before <= limit )); then
    problems+=("$path: $now lines, over the $limit-line limit; split it into a module folder")
  elif (( now > before )); then
    echo "::warning file=$path::$path grew from $before to $now lines; it is already over $limit, so split it when you can."
  fi
done < <(git diff --name-only --diff-filter=AMR "$base" "$head")

if (( ${#problems[@]} )); then
  printf 'Rust files too long:\n' >&2
  printf '  - %s\n' "${problems[@]}" >&2
  exit 1
fi
echo "Rust file sizes: ok"
