#!/usr/bin/env bash
# Block the agent's turn from ending while it still owns unreleased
# clone-pool clones. Read-only: never calls release/discard itself.
# Fails open (exit 0) for any session not using clone-pool, or if the
# binary isn't installed, or on malformed stdin.
set -uo pipefail

input=$(cat)
session_id=$(printf '%s' "$input" | jq -r '.session_id // empty' 2>/dev/null) || exit 0

if [ -z "$session_id" ]; then
  exit 0
fi

if ! command -v clone-pool >/dev/null 2>&1; then
  exit 0
fi

records=$(clone-pool sessions "$session_id" --json 2>/dev/null) || exit 0

if [ -z "$records" ] || [ "$records" = "[]" ]; then
  exit 0
fi

{
  echo "This session still owns clone-pool clone(s) that must be committed (or discarded) and released before your turn can end:"
  echo "$records" | jq -r '.[] | "  - \(.dest)  (pool: \(.pool_dir) \(.name))"'
  echo
  echo "For each: commit your changes (git add first -- release deletes untracked files) or run \`clone-pool discard <dest> <pool_dir> <name>\` to abandon them, then run:"
  echo "  clone-pool release <dest> <pool_dir> <name> --session \"$session_id\""
} >&2
exit 2
