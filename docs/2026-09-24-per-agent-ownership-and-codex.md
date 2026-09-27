# clone-pool agent plugin — per-agent ownership and Codex support

Date: 2026-09-24
Status: approved
Revises: `2026-09-13-session-ownership-plugin-design.md` (plugin sections)

## Problem

The plugin keyed clone ownership by session id, delivered to the agent as
`$CLONE_POOL_SESSION_ID` through `CLAUDE_ENV_FILE`, and enforced release
with a `Stop` hook only. Two gaps:

1. **Subagents.** Verified on Claude Code 2.1.282: a subagent's Bash calls
   see its parent's session id (`CLAUDE_CODE_SESSION_ID` and every
   `CLAUDE_ENV_FILE` export are inherited; no per-agent variable exists).
   A subagent's clones were therefore filed under the parent: the parent's
   `Stop` blocked on them — including while a background subagent still
   legitimately held one — and nothing held the subagent itself to
   releasing, since `SubagentStop` is a separate event from `Stop`.
   Agents could also share one clone, leaving it unclear who releases it.
2. **Codex CLI.** Codex (0.155) supports hooks and plugins, including
   `SessionStart`, `Stop`, `SubagentStart`, and `SubagentStop`, but has no
   `CLAUDE_ENV_FILE`, so the session-id export was a silent no-op there
   and `acquire --session ""` would be rejected.

## Decision

- **Owner id per agent.** A main agent owns clones under its hook
  `session_id`; a subagent under `<session_id>--agent-<agent_id>`. Owner
  ids are computed in one sourced helper, `plugin/scripts/owner-id.sh`.
  An id containing anything outside `[A-Za-z0-9_-]`, or a `session_id`
  starting with `-` or containing `--agent-` (so a main id can never
  collide with a subagent's), yields no owner id, and the hooks fail open.
- **Delivered through context.** `SessionStart` and `SubagentStart` run
  `session-start.sh`, which returns the agent's owner id as
  `additionalContext`. This is the one channel both harnesses support,
  and it is per-agent. The `CLAUDE_ENV_FILE` export is removed: it could
  only ever carry the parent's id into a subagent. Claude Code's
  `SessionStart` sources are startup, resume, clear, compact, and fork,
  so a main agent's id is re-announced after compaction and on resume
  (which keeps the session id; `--fork-session` is the flag that makes a
  new one). Both scripts decide main vs. subagent by whether the payload
  carries an `agent_id`, never by event name.
- **Enforced per agent.** `Stop` and `SubagentStop` both run
  `stop-guard.sh`, which derives the owner id from its own payload
  (`agent_id` present ⇒ subagent) and blocks only on that owner's clones.
- **Skill rule: one clone per agent.** Each agent acquires its own clone
  under its own owner id, never shares one, never works in a clone another
  agent acquired, and never uses an environment variable as an owner id.
  A subagent that uses its parent's id anyway files the clone under the
  parent, whose `Stop` then reports it — caught, not leaked.
- **Codex supported.** The standalone Codex CLI is no longer a non-goal;
  the same plugin installs via `codex plugin marketplace add` +
  `codex plugin add`.

No crate changes: owner ids are ordinary `--session` values.

## Verification

- `tests/plugin_hooks.rs` drives both scripts with hook payloads.
- Live Claude Code run (`claude -p --plugin-dir`): the main agent and a
  subagent each received a distinct owner id; `SubagentStop` blocked the
  subagent on its own clone only, `Stop` blocked the main agent on its own
  clone only, and both released.
- Live Codex run (`codex exec`, payloads logged): `SessionStart` fired
  once, for the main agent, with no `agent_id`; `SubagentStart` and
  `SubagentStop` carried the parent thread id as `session_id` and the
  same `agent_id` for the subagent; exit 2 blocks `Stop` and
  `SubagentStop` alike; each agent was blocked on its own clone only.
  Exercising `SubagentStop` required removing the injected
  release-before-finishing instruction from a test-only copy of the
  plugin, because the subagent otherwise released before finishing.
