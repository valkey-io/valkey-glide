#!/usr/bin/env bash
# Prints every path that differs from HEAD, NUL-terminated: staged changes,
# unstaged changes, and non-ignored untracked files. Exits non-zero when git
# cannot answer, so a caller never reads an empty list for a repository it
# could not inspect.
set -euo pipefail

cd "${1:-.}"
git rev-parse --is-inside-work-tree > /dev/null

{
    git diff --cached --name-only --no-renames -z HEAD --
    git diff --name-only --no-renames -z --
    git ls-files --others --exclude-standard --full-name -z -- :/
} | sort -zu
