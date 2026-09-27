#!/usr/bin/env bash
# SessionStart / SubagentStart: tell the starting agent its clone-pool
# owner id via additionalContext. Context injection is the one channel both
# Claude Code and Codex support (Codex has no CLAUDE_ENV_FILE), and it is
# per-agent: a subagent's Bash environment is inherited from its parent, so
# an environment variable could only ever carry the parent's id.
#
# Fails open (exit 0, no output) if clone-pool or jq isn't installed, stdin
# is malformed, or the payload lacks the ids needed to build an owner id.
set -uo pipefail

. "$(dirname "${BASH_SOURCE[0]}")/owner-id.sh"

command -v clone-pool >/dev/null 2>&1 || exit 0
command -v jq >/dev/null 2>&1 || exit 0

input=$(cat)
field() { printf '%s' "$input" | jq -r --arg k "$1" '.[$k] // empty' 2>/dev/null; }
session_id=$(field session_id) || exit 0
event=$(field hook_event_name) || exit 0
agent_id=$(field agent_id) || exit 0

[ -n "$session_id" ] || exit 0
# A SubagentStart payload without an agent_id can't name the subagent.
[ "$event" = SubagentStart ] && [ -z "$agent_id" ] && exit 0
owner=$(clone_pool_owner_id "$session_id" "$agent_id") || exit 0

# Keyed on agent_id, like stop-guard.sh: any payload naming an agent is
# about a subagent, whichever start event carried it.
if [ -n "$agent_id" ]; then
  context="clone-pool owner id for this subagent: $owner
It supersedes any clone-pool owner id inherited from a parent agent. Only relevant if you use the using-clone-pool skill: acquire your own clone with --session '$owner', release it with the same id before you finish, and never work in a clone another agent acquired."
else
  context="clone-pool owner id for this agent: $owner
Only relevant if you use the using-clone-pool skill: pass --session '$owner' to clone-pool acquire/release/sessions. Subagents are given their own owner id and must not use this one."
fi

jq -n --arg event "${event:-SessionStart}" --arg ctx "$context" \
  '{hookSpecificOutput: {hookEventName: $event, additionalContext: $ctx}}'
