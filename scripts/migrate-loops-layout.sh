#!/bin/sh
# One-off migration of a repository's .loops/ directory to the new layout:
#   1) .loops/workflows/*.toml (legacy loops)  -> .loops/loops/
#   2) .loops/pipelines/*.toml                 -> .loops/workflows/
#   3) .loops/pipeline-runs/                   -> .loops/workflow-runs/
# Not part of the product. See docs/migrations/2026-12-loops-layout.md.
set -eu

usage() {
    echo "usage: $0 [--dry-run] [<repo>]" >&2
    exit 2
}

dry=0
repo=
for arg in "$@"; do
    case $arg in
        --dry-run) dry=1 ;;
        -h | --help) usage ;;
        -*) usage ;;
        *)
            [ -z "$repo" ] || usage
            repo=$arg
            ;;
    esac
done
repo=${repo:-.}
[ -d "$repo" ] || { echo "error: not a directory: $repo" >&2; exit 1; }
cd "$repo"
L=.loops
[ -d "$L" ] || { echo "nothing to do: no $L directory"; exit 0; }

plan=$(mktemp)
trap 'rm -f "$plan"' EXIT HUP INT TERM

# A legacy loop file has [[stages]] and no [[steps]]. Checking this keeps the
# script idempotent: after step 2, .loops/workflows/ holds real workflows,
# which must not be moved to loops/ on a second run.
is_legacy_loop() {
    grep -q '^[[:space:]]*\[\[stages\]\]' "$1" && ! grep -q '^[[:space:]]*\[\[steps\]\]' "$1"
}

# Plan lines are "src<TAB>dst".
tab=$(printf '\t')
for f in "$L"/workflows/*.toml; do
    [ -f "$f" ] || continue
    is_legacy_loop "$f" || continue
    printf '%s%s%s\n' "$f" "$tab" "$L/loops/$(basename "$f")" >>"$plan"
done
for f in "$L"/pipelines/*.toml; do
    [ -f "$f" ] || continue
    printf '%s%s%s\n' "$f" "$tab" "$L/workflows/$(basename "$f")" >>"$plan"
done
if [ -d "$L/pipeline-runs" ]; then
    printf '%s%s%s\n' "$L/pipeline-runs" "$tab" "$L/workflow-runs" >>"$plan"
fi

if [ ! -s "$plan" ]; then
    echo "nothing to do: layout already migrated"
    exit 0
fi

# Abort before moving anything if a destination exists, or if two sources
# would land on the same destination. A step-1 source vacates its path, so
# it is not a conflict for step 2.
conflicts=0
while IFS=$tab read -r src dst; do
    vacated=$(cut -f1 "$plan" | grep -Fx -- "$dst" || true)
    if [ -e "$dst" ] && [ -z "$vacated" ]; then
        echo "conflict: $dst already exists (from $src)" >&2
        conflicts=1
    fi
done <"$plan"
dups=$(cut -f2 "$plan" | sort | uniq -d)
if [ -n "$dups" ]; then
    echo "conflict: several sources map to: $dups" >&2
    conflicts=1
fi
if [ "$conflicts" -ne 0 ]; then
    echo "aborted: nothing was moved" >&2
    exit 1
fi

tracked() {
    command -v git >/dev/null 2>&1 &&
        git ls-files --error-unmatch -- "$1" >/dev/null 2>&1
}

# Step order matters: .loops/workflows/ changes meaning, so the plan is
# already ordered 1, 2, 3 and is executed top to bottom.
while IFS=$tab read -r src dst; do
    if [ "$dry" -eq 1 ]; then
        echo "would move $src -> $dst"
        continue
    fi
    mkdir -p "$(dirname "$dst")"
    if tracked "$src"; then
        git mv -- "$src" "$dst"
    else
        mv -- "$src" "$dst"
    fi
    echo "moved $src -> $dst"
done <"$plan"
