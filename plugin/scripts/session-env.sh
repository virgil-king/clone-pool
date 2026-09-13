#!/usr/bin/env bash
# Write CLONE_POOL_SESSION_ID to CLAUDE_ENV_FILE so every subsequent Bash
# tool call in this session can pass it as `clone-pool acquire/release
# --session`. Guarded against overwriting on a resumed session.
set -euo pipefail

if [ -z "${CLONE_POOL_SESSION_ID:-}" ]; then
  jq -r '"export CLONE_POOL_SESSION_ID=\(.session_id)"' >> "$CLAUDE_ENV_FILE"
fi
