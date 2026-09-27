# Sourced by the hook scripts. Computes the clone-pool owner id for the
# agent a hook payload describes: the main agent owns clones under its
# session id, each subagent under `<session_id>--agent-<agent_id>`, so no
# agent's Stop/SubagentStop hook ever blocks on another agent's clones.
#
# Usage: clone_pool_owner_id <session_id> [<agent_id>]
# Prints the owner id; returns 1 (printing nothing) if either id contains
# anything outside [A-Za-z0-9_-], or session_id contains `--agent-` (which
# would let a main agent's id collide with a subagent's).
clone_pool_owner_id() {
  local session_id=$1 agent_id=${2:-}
  case $session_id in
    '' | -* | *[!A-Za-z0-9_-]* | *--agent-*) return 1 ;;
  esac
  if [ -z "$agent_id" ]; then
    printf '%s' "$session_id"
    return 0
  fi
  case $agent_id in
    *[!A-Za-z0-9_-]*) return 1 ;;
  esac
  printf '%s--agent-%s' "$session_id" "$agent_id"
}
