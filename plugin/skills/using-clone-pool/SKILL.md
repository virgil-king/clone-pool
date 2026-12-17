---
name: using-clone-pool
description: This skill should be used when an agent (in Claude Code or Codex, main agent or subagent) needs its own isolated, ADDITIONAL scratch git working copy to make changes in without touching its real checkout - e.g. to test a change, build in a sandbox, or give a parallel worker its own copy - and clone-pool is available on PATH. Also use it when a task tells you to work from a clone-pool pool (a pool, repo and sha), to keep work across turns or sessions, or to hand commits to or receive them from another agent through a pool (retain, stage, merge, push). Do not use this to re-acquire a working directory an external orchestrator already handed you, and never share one clone between agents. Also use this skill when a Stop or SubagentStop hook blocks you from finishing because a clone-pool clone is still acquired: it explains how to commit, retain or discard changes and release the clone.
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

## Keep your work: commit, then retain

Release returns the clone to the pool for someone else: it **deletes untracked files**, and your commits go with the clone. A commit survives a release only once it is **retained** in the pool. Before releasing work you or anyone else will need again, `git add` it, commit it, and retain it:

```bash
cd <dest>
git add -A
git commit -m "..."
clone-pool retain <dest> <pool-dir> <name> --namespace <namespace>
```

`retain` keeps the clone's `HEAD` (or each `--commit <rev>` you pass) under `<namespace>` and prints the full sha of each commit kept. Uncommitted changes are not kept; it warns if there are any. Use the namespace your task gave you; if it gave none, use one that names your task. Anyone can later `clone-pool acquire ... --commit <sha>` at a retained sha.

`clone-pool reachable <pool-dir> <name> <sha>` prints `held` if the commit is retained (or was pushed through the pool), and `not-held` (exit 1) if not. Use it to confirm a sha someone reported is retained.

## Keeping work across turns

The stop hook makes you release every clone before your turn ends, so a clone lasts one turn. To continue the work next turn, or in a later session:

1. Before releasing, commit and `retain` as above.
2. Note the pool directory, repo name and sha where you, or a later session, will find them: in your task notes (an issue comment, a pause summary, or whatever record your task keeps). Within one session the sha is also in your conversation; the note covers a later session.
3. Release.
4. Next turn, `clone-pool acquire <pool-dir> <name> <dest> --commit <sha> --session '<owner-id>'` and carry on.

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

## Handing work between agents

Agents pass commits through a shared pool, never by sharing a clone or by pushing branches to each other. Retained commits are named by sha and namespace only; a branch name appears only when the work is pushed upstream.

**Giving work** (you were told a pool, repo, starting sha and a namespace to deliver into):

1. Acquire at the starting sha, work, and commit.
2. When done, retain your final commit under the namespace you were given: `clone-pool retain <dest> <pool-dir> <name> --namespace <namespace>`.
3. Release the clone, and report the sha, e.g. "done; retained `<sha>` under `<namespace>`".

**Receiving work** (another agent reported a sha):

1. Acquire a clone at the commit you are integrating into: your own last retained sha, or an upstream topic branch's tip, which `clone-pool ensure <pool-dir> <name> --branch <topic>` prints.
2. Bring the reported commit in: `clone-pool stage <dest> <pool-dir> <name> --commit <sha>`. It fails if the pool's mirror does not have that sha: ask the sender to retain it. (Success alone does not prove the sender retained it; `reachable` does.) `--namespace <namespace>` instead stages everything retained under a namespace and the namespaces nested in it, and prints how many retained refs that is, warning when there are none. Staging does not move `HEAD`.
3. Review it (`git log HEAD..<sha>`, `git diff HEAD...<sha>`), then merge it: `git merge <sha>`.
4. Retain the result under your own namespace: `clone-pool retain <dest> <pool-dir> <name> --namespace <your-namespace>`, which prints the merged sha.
5. Push it to a topic branch: `clone-pool push <pool-dir> <name> --commit <merged-sha> --branch <topic>`. **Never push to `main` or the repository's default branch**; landing work there is the user's call.
6. Release the clone.

`push` creates the branch if it is missing and otherwise only fast-forwards it, then records the commit in the pool's merge ledger. It prints one line starting with the outcome:

- `created`, `pushed`, `already-at-tip`: done (exit 0).
- `not-fast-forward`: the branch has commits yours lacks. Get its tip with `clone-pool ensure <pool-dir> <name> --branch <topic>`, stage that sha into a clone holding your work, merge, retain, and push again.
- `lease-stale`, `ref-already-exists`, `target-branch-missing`: the branch moved while you pushed. Push again.
- `other-git-error`: the push itself failed; the line carries git's reason (network, credentials, a server-side rule).
- No outcome line, only `error: ...`: push stopped before pushing, because the pool's mirror lacks the commit (retain it) or upstream could not be read (network, credentials).

When the whole piece of work has landed, whoever coordinates it drops the namespaces: `clone-pool drop <pool-dir> <name> --namespace <namespace>` drops a namespace and every namespace nested in it. Pushed commits stay in the ledger.

## If a hook blocks you from finishing

The plugin's `Stop` hook fires whenever a main agent is about to yield control back to the user (the end of every turn, not only when the whole session ends); its `SubagentStop` hook fires whenever a subagent is about to return its result. Either lists every clone *you* still own, identified by `<dest>` (and its `<pool-dir>`/`<name>`), along with the exact release command for your owner id. For each one listed: commit and retain, or discard, as above, then release it. This is enforcement, not a suggestion — you cannot finish with an outstanding clone, and a blocked finish repeats the same message until every listed clone is released. If a listed clone cannot be released, `abandon` it as above. If a listed `<dest>` was deleted by other means, run `clone-pool abandon <dest> <pool-dir> <name>` to free the path; outstanding records pointing at a missing absolute `<dest>` are pruned automatically the next time they're read.

## Checking what you own

```bash
clone-pool sessions '<owner-id>'
clone-pool sessions '<owner-id>' --json
```

Empty text output, or a `[]` JSON array, means nothing is outstanding.
