#!/usr/bin/env bash
# Stop / SubagentStop: block the agent from finishing while it still owns
# unreleased clone-pool clones. Only the finishing agent's own clones count
# (see owner-id.sh), so a parent is never blocked by a subagent's clone or
# vice versa. Read-only: never calls release/discard itself.
#
# Fails open (exit 0, no output) for any agent not using clone-pool, if
# clone-pool or jq isn't installed, or on malformed stdin.
set -uo pipefail

. "$(dirname "${BASH_SOURCE[0]}")/owner-id.sh"

command -v jq >/dev/null 2>&1 || exit 0

input=$(cat)
field() { printf '%s' "$input" | jq -r --arg k "$1" '.[$k] // empty' 2>/dev/null; }
session_id=$(field session_id) || exit 0
agent_id=$(field agent_id) || exit 0

[ -n "$session_id" ] || exit 0
owner=$(clone_pool_owner_id "$session_id" "$agent_id") || exit 0

command -v clone-pool >/dev/null 2>&1 || exit 0
records=$(clone-pool sessions --json -- "$owner" 2>/dev/null) || exit 0
printf '%s' "$records" | jq -e 'type == "array" and length > 0' >/dev/null 2>&1 || exit 0

{
  echo "You still own clone-pool clone(s) that must be committed (or discarded) and released before you can finish:"
  echo "$records" | jq -r '.[] | "  - \(.dest)  (pool: \(.pool_dir) \(.name))"'
  echo
  echo "For each: commit your changes (git add first -- release deletes untracked files) or run \`clone-pool discard <dest> <pool_dir> <name>\` to abandon them, then run:"
  echo "  clone-pool release <dest> <pool_dir> <name> --session '$owner'"
} >&2
exit 2
