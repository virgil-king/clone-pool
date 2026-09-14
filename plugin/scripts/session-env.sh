#!/usr/bin/env bash
# Write CLONE_POOL_SESSION_ID to CLAUDE_ENV_FILE so every subsequent Bash
# tool call in this session can pass it as `clone-pool acquire/release
# --session`. Guarded against overwriting on a resumed session.
# Fails open (exit 0) if CLAUDE_ENV_FILE isn't set, jq isn't installed,
# stdin is malformed, or the hook payload has no session_id — mirroring
# stop-guard.sh's fail-open behavior.
set -uo pipefail

if [ -z "${CLAUDE_ENV_FILE:-}" ]; then
  exit 0
fi

if ! command -v jq >/dev/null 2>&1; then
  exit 0
fi

if [ -z "${CLONE_POOL_SESSION_ID:-}" ]; then
  input=$(cat)
  session_id=$(printf '%s' "$input" | jq -r '.session_id // empty' 2>/dev/null) || exit 0

  if [ -n "$session_id" ]; then
    jq -n -r --arg id "$session_id" '"export CLONE_POOL_SESSION_ID=\($id|@sh)"' >> "$CLAUDE_ENV_FILE"
  fi
fi
