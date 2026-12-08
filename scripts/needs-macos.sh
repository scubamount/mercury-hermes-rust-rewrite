#!/usr/bin/env bash
# Print false only when BASE and HEAD differ exclusively in documentation or CI metadata.
# A failed diff also requires macOS. Disable rename detection to check both paths of a move.
set -euo pipefail

if git diff --quiet --no-ext-diff --no-renames "$1" "$2" -- \
    ':(top,exclude,literal)README.md' \
    ':(top,exclude,literal)AGENTS.md' \
    ':(top,exclude,glob)docs/**/*.md' \
    ':(top,exclude,glob)upstream/ports/**/*.md' \
    ':(top,exclude,glob).github/ISSUE_TEMPLATE/**' \
    ':(top,exclude,literal).github/PULL_REQUEST_TEMPLATE.md' \
    ':(top,exclude,literal).github/CODEOWNERS' \
    ':(top,exclude,literal).github/dependabot.yml'; then
  echo false
else
  echo true
fi
