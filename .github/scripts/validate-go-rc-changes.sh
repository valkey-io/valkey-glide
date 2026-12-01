#!/usr/bin/env bash
# Run from the repository root after the RC patch or the RC workload.
set -eo pipefail

label="${1:?Usage: validate-go-rc-changes.sh <label>}"
changed_paths_file="$(mktemp)"
trap 'rm -f "$changed_paths_file"' EXIT
bash "$(dirname "${BASH_SOURCE[0]}")/changed-paths.sh" > "$changed_paths_file"

unexpected_paths=()
while IFS= read -r -d '' path; do
    case "$path" in
        go/go.mod|go/go.sum|go/benchmarks/go.mod|go/benchmarks/go.sum)
            ;;
        *)
            unexpected_paths+=("$path")
            ;;
    esac
done < "$changed_paths_file"
if (( ${#unexpected_paths[@]} > 0 )); then
    echo "Unexpected worktree changes after $label:"
    echo "Worktree status (first 200 entries):"
    git status --short --untracked-files=all | sed -n '1,200p'
    echo "Unexpected paths (first 200 entries):"
    printf '  %s\n' "${unexpected_paths[@]}" | sed -n '1,200p'
    exit 1
fi
