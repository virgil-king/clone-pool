---
name: using-clone-pool
description: This skill should be used when an agent needs an isolated, ADDITIONAL scratch git working copy to make changes in without touching its real checkout - e.g. to test a change, build in a sandbox, or hand work to a parallel worker - and clone-pool is available on PATH. Do not use this to re-acquire a working directory an external orchestrator (e.g. curia) already handed you - that directory is already a clone-pool allocation, and this skill is for acquiring something in addition to it. Also use this skill when a Stop hook blocks ending your turn because a clone-pool clone is still acquired: it explains how to commit or discard changes and release the clone.
---

Use `clone-pool` to get a disposable, commit-addressed git clone to work in, then release it back to the pool when done. Your turn cannot end while you still own an unreleased clone — release promptly, not at the end of a long task, to avoid getting blocked later.

## When NOT to use this

If your current working directory was already handed to you by an external orchestrator (for example, a `curia`-orchestrated implementer agent's working directory is already a clone-pool allocation the orchestrator acquired and will release itself), do not `clone-pool acquire` anything for that directory — it is not yours to acquire, and doing so is redundant. This skill is for an *additional* scratch clone beyond whatever you were already given, not a substitute for it.

## Session id

The plugin's own `SessionStart` hook exports `$CLONE_POOL_SESSION_ID` into every Bash tool call for this session. Always pass it as `--session "$CLONE_POOL_SESSION_ID"` on `acquire` and `release` — never invent or guess a session id.

## Bootstrap a pool (once per repo)

Skip this section if the pool and template already exist.

```bash
clone-pool add <pool-dir> <name> <source-url-or-path> [--branch <branch>]
```

Prints the resolved HEAD SHA. If the template already exists but might be missing a branch:

```bash
clone-pool ensure <pool-dir> <name> --branch <branch>
```

## Acquire a clone

```bash
clone-pool acquire <pool-dir> <name> <dest> --commit <sha> \
  --session "$CLONE_POOL_SESSION_ID"
```

`<dest>` must not already exist; its parent directory must. Work inside `<dest>` exactly as in a normal checkout.

## Commit before releasing

Release **deletes untracked files** as part of returning the clone to the pool. Before releasing, `git add` anything worth keeping and commit it — otherwise it is gone.

```bash
cd <dest>
git add -A
git commit -m "..."
```

## Release

```bash
clone-pool release <dest> <pool-dir> <name> --session "$CLONE_POOL_SESSION_ID"
```

Fails if tracked files still have uncommitted changes — commit them first.

## Abandoning work instead

To throw away in-progress work rather than commit it:

```bash
clone-pool discard <dest> <pool-dir> <name>
clone-pool release <dest> <pool-dir> <name> --session "$CLONE_POOL_SESSION_ID"
```

`discard` hard-resets and cleans `<dest>` so `release` will then succeed.

## Multiple clones in one session

Acquiring from several pools/repos in the same session is supported — each call with `--session "$CLONE_POOL_SESSION_ID"` is tracked independently, and all of them must be released before your turn can end.

## If a Stop hook blocks you

The plugin's `Stop` hook fires at the end of every turn (whenever you're about to yield control back to the user) — not only when the whole session ends. It lists every clone this session still owns, identified by `<dest>` (and its `<pool-dir>`/`<name>`), whenever one is outstanding. For each one listed: commit or discard as above, then release it. This is enforcement, not a suggestion — your turn cannot end with an outstanding clone, and a blocked stop repeats the same message until every listed clone is released, so address all of them before trying to finish your turn again. If a listed `<dest>` was deleted by other means, run `clone-pool sessions "$CLONE_POOL_SESSION_ID"` — outstanding records pointing at a missing absolute `<dest>` are pruned automatically the next time they're read.

## Checking what a session owns

```bash
clone-pool sessions "$CLONE_POOL_SESSION_ID"
clone-pool sessions "$CLONE_POOL_SESSION_ID" --json
```

Empty text output, or a `[]` JSON array, means nothing is outstanding.
