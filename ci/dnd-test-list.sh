#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
export LC_ALL=C
new=$(mktemp)
{
  cargo nextest list --color never --run-ignored all -T oneline -p wezterm-escape-parser -p wezterm-term -p mux -p window -p wezterm-gui 2>/dev/null
  for f in term/tests/dnd/*.txt; do echo "scenario $f"; done
} | sort -u > "$new"
[ "${1:-}" = "--check" ] || { cat "$new"; rm -f "$new"; exit 0; }
missing=$(grep -vxFf "$new" ci/dnd-tests.txt || true)
added=$(grep -vxFf ci/dnd-tests.txt "$new" || true)
rm -f "$new"
[ -z "$added" ] || printf 'NOTICE: tests not in ci/dnd-tests.txt, add them:\n%s\n' "$added"
[ -z "$missing" ] || { printf 'ERROR: tests removed or renamed, restore them or get the change reviewed:\n%s\n' "$missing"; exit 1; }
