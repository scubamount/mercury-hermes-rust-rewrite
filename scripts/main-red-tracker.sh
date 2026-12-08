#!/usr/bin/env bash
# Keep one issue open, labelled main-red, while main's Build fails, and close it when main passes
# again. A failed run opens the issue or rewrites its body with that run's failures
# (scripts/ci-failures.sh); a passing run closes it. No issue per run and no comment per run.
#
# Usage: scripts/main-red-tracker.sh <owner/repo> <run-id>   (DRY_RUN=1 prints the change instead)
set -euo pipefail
repo=$1
run=$2
label=main-red
here=$(dirname "$0")

info=$(gh api "repos/$repo/actions/runs/$run" --jq '[.conclusion // "", .head_sha, .html_url, .head_branch, .event] | @tsv')
IFS=$'\t' read -r conclusion sha url branch event <<<"$info"
[[ "$branch" == main && "$event" == push ]] || { echo "Run $run is not a push to main."; exit 0; }
# A run older than main's newest finished Build must not reopen or close the issue.
newest=$(gh api "repos/$repo/actions/workflows/build.yml/runs?branch=main&event=push&status=completed&per_page=1" --jq '.workflow_runs[0].id')
[[ "$newest" == "$run" ]] || { echo "Run $run is not main's newest finished Build ($newest)."; exit 0; }

issue=$(gh issue list -R "$repo" --label "$label" --state open --json number --jq '.[0].number // empty')
case $conclusion in
  success)
    [[ -n "$issue" ]] || { echo "Main passes and no issue is open."; exit 0; }
    if [[ "${DRY_RUN:-}" == 1 ]]; then echo "Would close #$issue."; exit 0; fi
    gh issue close -R "$repo" "$issue" --comment "Main passes again at \`${sha:0:7}\` ($url)."
    exit 0 ;;
  failure|timed_out) ;;
  *) echo "Run $run ended $conclusion; leaving the issue alone."; exit 0 ;;
esac

body="${TMPDIR:-/tmp}/main-red-$run.md"
{
  echo "Main's Build fails at \`${sha:0:7}\`: $url"
  echo
  echo "Every pull request's merge commit includes main, so these failures show up on pull requests too until main is fixed. This issue closes itself when main's Build passes."
  gh api "repos/$repo/actions/runs/$run/jobs?filter=latest&per_page=100" --paginate \
    --jq '.jobs[] | select(.conclusion == "failure" or .conclusion == "timed_out" or .conclusion == "cancelled")
          | select(.name != "Build passed") | [.name, .html_url, .id, .conclusion] | @tsv' |
  while IFS=$'\t' read -r name job_url id job_conclusion; do
    echo
    echo "### [$name]($job_url) ($job_conclusion)"
    # A cancelled job on main usually never got a runner: its log says nothing useful.
    if [[ "$job_conclusion" == cancelled ]]; then echo "Cancelled before it finished; rerun the failed jobs."; continue; fi
    echo '```text'
    "$here/ci-failures.sh" "$repo" "$id" 30 | sed 's/```/` ` `/g'
    echo '```'
  done
} > "$body"

if [[ "${DRY_RUN:-}" == 1 ]]; then echo "Would ${issue:+update #$issue}${issue:-open an issue}:"; cat "$body"; exit 0; fi
if [[ -n "$issue" ]]; then
  gh issue edit -R "$repo" "$issue" --body-file "$body" >/dev/null
  echo "Updated #$issue."
else
  gh label create "$label" -R "$repo" --color B60205 --description "Main's Build is failing" 2>/dev/null || true
  gh issue create -R "$repo" --label "$label" --title "Main's Build is failing" --body-file "$body"
fi
