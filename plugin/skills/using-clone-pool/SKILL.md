---
name: using-clone-pool
description: This skill should be used when an agent (in Claude Code or Codex, main agent or subagent) needs its own isolated, ADDITIONAL scratch git working copy to make changes in without touching its real checkout - e.g. to test a change, build in a sandbox, or give a parallel worker its own copy - and clone-pool is available on PATH. Do not use this to re-acquire a working directory an external orchestrator already handed you, and never share one clone between agents. Also use this skill when a Stop or SubagentStop hook blocks you from finishing because a clone-pool clone is still acquired: it explains how to commit or discard changes and release the clone.
---

Use `clone-pool` to get a disposable, commit-addressed git clone to work in, then release it back to the pool when done. You cannot finish (end your turn, or as a subagent, return your result) while you still own an unreleased clone — release promptly, not at the end of a long task, to avoid getting blocked later.

## When NOT to use this

If your current working directory was already handed to you by an external orchestrator (it may already be a clone-pool allocation the orchestrator acquired and will release itself), do not `clone-pool acquire` anything for that directory — it is not yours to acquire, and doing so is redundant. This skill is for an *additional* scratch clone beyond whatever you were already given, not a substitute for it.

## Your owner id

Every clone is owned by exactly one agent. The plugin's hooks put your owner id in your context at startup, as a line reading either `clone-pool owner id for this agent: <id>` (a main agent) or `clone-pool owner id for this subagent: <id>` (a subagent). Pass that exact id as `--session '<id>'` on every `acquire`, `release`, and `sessions` call below.

- A subagent's id supersedes any id it inherited from its parent — never use a parent's id, and never use an environment variable (such as `$CLAUDE_CODE_SESSION_ID`) as an owner id: a subagent's environment is its parent's, so those name the parent.
- Never invent or guess an owner id. If no such line is in your context, the plugin isn't active for you — don't acquire a clone, because nothing would hold you to releasing it.

## One clone per agent

- Each agent that needs a scratch clone acquires its own, under its own owner id. Never share a clone between agents.
- Never hand a clone you acquired to a subagent to work in, and never work in a clone another agent acquired. Its owner may release it (deleting untracked files and recycling the directory) while you are still using it.
- When dispatching a subagent that needs an isolated working copy, tell it to acquire its own with this skill rather than passing it a path.
- Each agent releases only the clones it acquired. A subagent is blocked from returning its result until it releases its own clones; as long as each agent uses its own owner id, a parent is never blocked by a subagent's clones, and vice versa.

## Finding the pool

Use the pool directory and repo name your context gives you. Never invent a pool location: a pool is only reused (and its recycled slots only pay off) when every agent uses the same one. If you haven't been given a pool, ask rather than creating one.

## Bootstrap a pool (once per repo)

Only when you've been given a pool directory whose mirror doesn't exist yet.

```bash
clone-pool add <pool-dir> <name> <source-url-or-path> [--branch <branch>]
```

Prints the resolved HEAD SHA. To land a branch's current tip in an existing mirror:

```bash
clone-pool ensure <pool-dir> <name> --branch <branch>
```

## Acquire a clone

```bash
clone-pool acquire <pool-dir> <name> <dest> --commit <sha> --session '<owner-id>'
```

`<dest>` must not already exist (acquire refuses it and leaves it alone); missing parent directories are created. Work inside `<dest>` exactly as in a normal checkout.

## Commit before releasing

Release **deletes untracked files** as part of returning the clone to the pool. Before releasing, `git add` anything worth keeping and commit it — otherwise it is gone.

```bash
cd <dest>
git add -A
git commit -m "..."
```

## Release

```bash
clone-pool release <dest> <pool-dir> <name> --session '<owner-id>'
```

Fails if tracked files still have uncommitted changes — commit them first.

## Abandoning work instead

To throw away in-progress work rather than commit it:

```bash
clone-pool discard <dest> <pool-dir> <name>
clone-pool release <dest> <pool-dir> <name> --session '<owner-id>'
```

`discard` hard-resets and cleans `<dest>` so `release` will then succeed.

If `release` still fails — the clone's `acquire` never finished, it is broken, or its directory was deleted — give it up entirely instead:

```bash
clone-pool abandon <dest> <pool-dir> <name>
```

`abandon` removes whatever is at `<dest>`, keeping nothing, and frees the path so it can be acquired again; your ownership record for it goes with the directory. Deleting the directory yourself also drops the ownership record, but leaves the path reserved until you `abandon` it.

## Multiple clones

One agent may acquire from several pools/repos — each call with the same `--session '<owner-id>'` is tracked independently, and all of them must be released before you can finish.

## If a hook blocks you from finishing

The plugin's `Stop` hook fires whenever a main agent is about to yield control back to the user (the end of every turn, not only when the whole session ends); its `SubagentStop` hook fires whenever a subagent is about to return its result. Either lists every clone *you* still own, identified by `<dest>` (and its `<pool-dir>`/`<name>`), along with the exact release command for your owner id. For each one listed: commit or discard as above, then release it. This is enforcement, not a suggestion — you cannot finish with an outstanding clone, and a blocked finish repeats the same message until every listed clone is released. If a listed clone cannot be released, `abandon` it as above. If a listed `<dest>` was deleted by other means, run `clone-pool abandon <dest> <pool-dir> <name>` to free the path; outstanding records pointing at a missing absolute `<dest>` are pruned automatically the next time they're read.

## Checking what you own

```bash
clone-pool sessions '<owner-id>'
clone-pool sessions '<owner-id>' --json
```

Empty text output, or a `[]` JSON array, means nothing is outstanding.
