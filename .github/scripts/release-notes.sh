#!/usr/bin/env bash
# Prints what CHANGELOG.md says about a version: its own section (## 0.5.0), or "## Next version" when it has none.
# Nothing notices a "Next version" already published: rename it to its number after a release.
set -euo pipefail
section() {
    tr -d '\r' < CHANGELOG.md | awk -v title="## $1" '/^## / { on = ($0 == title); next } on' | sed '/./,$!d'
}
notes=$(section "$1")
[ -n "$notes" ] || notes=$(section "Next version")
if [ -z "$notes" ]; then
    echo "::error::CHANGELOG.md says nothing about version $1: add a section '## $1' or '## Next version'" >&2
    exit 1
fi
printf '%s\n' "$notes"
