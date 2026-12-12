# clone-pool agent plugin

A plugin for Claude Code and Codex (both load this same layout) that lets
agents acquire their own pooled git clones and holds each agent to
releasing them before it finishes. Agent-facing usage lives in the skill,
[`skills/using-clone-pool/SKILL.md`](skills/using-clone-pool/SKILL.md);
this file covers how the plugin works.

## Layout

- `.claude-plugin/plugin.json` — plugin manifest. The repo-root
  `.claude-plugin/marketplace.json` publishes it as a marketplace.
- `hooks/hooks.json` — wires the four hooks below to the scripts.
- `scripts/owner-id.sh` — the one place owner ids are computed; sourced by
  both scripts.
- `scripts/session-start.sh` — `SessionStart` and `SubagentStart`.
- `scripts/stop-guard.sh` — `Stop` and `SubagentStop`.
- `skills/using-clone-pool/` — the skill.

## Owner ids

Every clone is recorded under the owner id of the agent that acquired it
(`clone-pool acquire ... --session <owner-id>`):

- a main agent's owner id is its hook `session_id`;
- a subagent's is `<session_id>--agent-<agent_id>`.

Subagents need their own id because they share their parent's
`session_id`, and their parent's environment, in both Claude Code and
Codex. The per-agent `agent_id` only appears in hook payloads, so
`session-start.sh` hands each starting agent its id through
`additionalContext`. It uses context rather than an environment variable
because Codex has no `CLAUDE_ENV_FILE`, and an environment variable would
leak the parent's id into every subagent anyway.

`stop-guard.sh` derives the same owner id from its own payload and checks
only that owner's clones. The CLI
[verifies each allocation](../docs/design.md#session-ownership)
so a path reused by another owner cannot block the first agent.
A subagent's outstanding clones block only that subagent, even when
its parent finishes while the subagent is still running.

## Hook contracts

- Both scripts fail open: exit 0 with no output when `clone-pool` or `jq`
  is missing, stdin is malformed, a required id is absent, or an id
  contains anything outside `[A-Za-z0-9_-]` (a `session_id` also may not
  start with `-` or contain `--agent-`). The Stop guard also fails open if
  the CLI cannot read the index or verify an allocation.
- Ownership follows the owner id, not the conversation. Anything that
  gives an agent a new `session_id` — `/clear` or `--fork-session` in
  Claude Code — leaves clones acquired under the old id outside every stop
  hook; find them with `clone-pool sessions <old-id>`. `SessionStart`
  reruns after compaction, but `SubagentStart` does not, so a subagent
  whose context is compacted may lose its owner id line.
- `stop-guard.sh` is read-only. It exits 2, listing the agent's
  outstanding clones and the exact release command on stderr, when that
  owner id has any. It never releases or discards anything itself.
- Sessions that never run `clone-pool acquire --session` — including
  agents whose working clone an orchestrator allocates and releases
  through the anonymous library API — have no records, so the stop hooks
  never block them.

## Install

Claude Code:

```
/plugin marketplace add <path-to-this-repo>
/plugin install clone-pool@clone-pool
```

or `claude --plugin-dir <path-to-this-repo>/plugin` for a one-off session.

Codex:

```
codex plugin marketplace add <path-to-this-repo>
codex plugin add clone-pool@clone-pool
```

Codex runs plugin hooks only after you trust them (recorded under
`[hooks.state]` in `~/.codex/config.toml`);
`codex exec --dangerously-bypass-hook-trust` skips that check for a
one-off run.

Both need `clone-pool` and `jq` on `PATH`.

## Tests

`tests/plugin_hooks.rs` drives both scripts with Claude Code/Codex hook
payloads against the built binary.
