# clone-pool — Retained objects

Date: 2026-05-17
Status: implemented
Companion to: `2026-04-14-clone-pool-design.md`,
`2026-05-15-umbrella-layout.md`

## Summary

A clone pool's normal lifecycle wipes every working-tree change at
`release`: tracked changes are rejected, untracked files are cleaned, and
the slot is recycled at whatever commit it carried. Commits stay
reachable in the slot's object database but only by accident — the next
allocator may pick that slot, fast-forward it past the commits, and let
git GC them.

The retain machinery is the escape hatch: a caller that knows it wants
specific commits to survive `release` can copy them into a per-repo
**bare retain repository** (`<repo_dir>/retained.git/`) under a named
namespace. A later `allocate` for one of those SHAs picks them back up
out of the retain repo instead of failing with "reference is not a
tree". At job teardown the caller drops the namespace and the objects
become unreachable (subject to git GC).

This doc covers what retain solves, how the on-disk layout works, the
lifecycle calls (`retain_commits`, `allocate`, `drop_retained`,
`push_retained_to_upstream`), concurrency, GC, and the tradeoffs.

## Motivation

The motivating consumer is council-skookum's PR workflow. An
implementer agent gets a clone, makes commits, and may then **yield
back to its manager** (AskManager) before its work is done. From the
pool's point of view the clone is now eligible for release: the agent
isn't using it, and parking it long-term burns a slot. But the WIP
commits the agent made need to survive that release, because a later
iteration of the same job will re-allocate at one of those SHAs and
continue.

Without retain, the options are all bad:

- **Park the slot forever.** Bounds pool throughput by max-concurrent
  yielded jobs.
- **Push to a long-lived branch on the template.** Pollutes the template
  with per-job branches; template mutation is otherwise read-only.
- **Push to origin.** Leaks WIP to a remote and requires a tracked
  branch namespace upstream.
- **Skip release entirely.** Same as park; same bound.

Retain gives the WIP commits a home that is (a) per-repo, (b) bare (no
working tree to manage), (c) namespaced so unrelated jobs don't tangle,
and (d) detached from the template so the template stays a pristine
mirror.

## Layout

```
<repo_dir>/retained.git/      # bare git repo, lazy-created
└── refs/retained/<namespace>/<sha>
```

The retain repo lives inside the umbrella per-repo directory introduced
in `2026-05-15-umbrella-layout.md`. It is bare (no working tree) and
created with `git init --bare` on first use of
[`retain_commits`](../src/lib.rs) — pools that never retain anything
never pay for the directory.

Inside, retained commits are anchored by refs of the form
`refs/retained/<namespace>/<sha>`. Both components carry meaning:

- **`<namespace>`** scopes refs to a logical job, e.g. `"pr-3"`. Drop
  the whole job's retained objects at teardown with
  `RepoPool::drop_retained(namespace)`. Different jobs that retain the
  same SHA do so under their own namespace — `drop_retained("pr-3")`
  does not affect `refs/retained/pr-4/<same-sha>`.
- **`<sha>`** in the ref path is redundant against the ref target
  (which is also `<sha>`) but lets a job retain many unrelated commits
  under the same namespace without colliding. Each retained commit is
  its own ref; there is no implicit ordering or chain.

## Lifecycle

### `RepoPool::retain_commits(clone, namespace, &shas)`

Push a list of SHAs from `clone` into the retain repo under
`refs/retained/<namespace>/<sha>`. Lazy-creates `retained.git/` on first
call. Idempotent in two ways:

- A SHA already present in the retain repo (under any namespace) is
  skipped — push is unnecessary but the ref is still written by the
  push command, so re-retaining is cheap.
- A SHA absent from `clone` is silently skipped rather than erroring.
  This matters because the retain list is often computed from job
  metadata that may be stale (e.g. the manager remembers SHAs from a
  previous attempt that no longer exist in the current clone). The
  release path should not be hostage to a stale list.

Push failures (the `git push` itself, not the absent-SHA case) are
logged to stderr and skipped — the SHA simply isn't retained, and the
caller's release path proceeds. Genuine `has_commit` IO errors on the
clone do propagate (a fork/exec failure or a "not a git repo" outcome
must not be silently collapsed to "absent", because that would drop a
SHA that may then be GC'd).

### `RepoPool::allocate(dest, base_commit)` — the retain hit path

The allocator's normal fast paths are (1) take a recycled slot that
already has the commit, (2) take any recycled slot and fast-forward,
(3) fresh-clone from the template. The retain mechanism inserts a
fourth case between (2) and (3):

```text
take_free_slot()? returns None
    └─> retain_repo exists AND has_commit(retain_repo, base_commit)?
            ├─ yes: clone_local(template, dest)
            │       git fetch <retain_repo> +refs/retained/*:refs/retained/*
            │       reset_to(dest, base_commit)
            └─ no:  clone_local(template, dest)
                    reset_to(dest, base_commit)   # the original fallback
```

Without this, allocating at a retained WIP SHA would fail at
`reset_to` with "fatal: reference is not a tree" — the SHA isn't in the
template and isn't in any slot. The retain hit path fetches all retain
refs in one shot (wildcard refspec) and then resets HEAD to the
requested base.

The fetched refs land in the destination clone under
`refs/retained/<ns>/<sha>`. **This currently leaks into recycled slots**
on release; that gap is tracked as C6 in
`docs/2026-05-14-review-findings.md` and is independent of the retain
design itself.

### `RepoPool::drop_retained(namespace)`

Lists every ref under `refs/retained/<namespace>/` via
`git for-each-ref` and deletes each with `git update-ref -d`. The
objects themselves become unreachable but stay on disk until git GC
runs — see "GC and unbounded growth" below.

Idempotent: no-op when the namespace has no refs, and no-op when
`retained.git/` doesn't exist at all. Per-ref deletion failures are
logged and skipped rather than aborting the loop.

### `RepoPool::push_retained_to_upstream(sha, target_branch, expected_target_at)`

The PR workflow's merge step. Once a job's retained artifact is the
final commit to land, the merge service pushes it directly from the
retain repo to upstream — **without allocating a clone**. The retain
repo already has every commit needed; allocating a working clone just
to `git push` from it would be wasteful.

The push is a `--force-with-lease=<branch>:<expected_target_at>`
compare-and-swap, so concurrent merges from other jobs are rejected
(returning `LeaseStale`) rather than silently overwritten. A companion
`preflight_push_retained` returns the upstream's current tip and a
fast-forward-ok flag; the merge service typically calls preflight, then
push, then retries on `LeaseStale` with the new tip.

Preflight needs both the upstream tip and the retained SHA in a single
git repo for the ancestry check. It fetches the upstream tip into
`retained.git` temporarily — this writes objects and `FETCH_HEAD` into
the retain repo. See "Concurrency" below for why the latter is a
documented side-effect.

## Concurrency

The retain repo is shared across all callers operating on the same pool.
Mutations come from three places:

- `retain_commits` — `git push` into the retain repo (write).
- `preflight_push_retained` — `git fetch` upstream → retain repo
  (write).
- `drop_retained` — `git update-ref -d` (write).
- `push_retained_to_upstream` — `git push` from the retain repo to
  origin (read, plus possibly an additional `fetch` if preflight
  hasn't already populated the tip).

A dedicated **retain lock** (`flock` on `<repo_dir>/retained.lock`,
distinct from the pool lock at `<repo_dir>/lock`) serializes the
*local structural* mutations — `retain_commits` (which both creates
the bare repo on first use and pushes refs into it) and `drop_retained`
(ref deletes). This is what closes the double-`git init --bare` race:
without it, two callers can each observe a missing repo and interleave
init, leaving a malformed bare layout. The lock is held only across
local git invocations, **never across network I/O**.

The retain lock is deliberately separate from the pool lock so retain
traffic can overlap `allocate`'s lock-free finishing phase, and so the
two locks never nest (no deadlock surface).

The read/network paths do **not** take the retain lock:
`push_retained_to_upstream` reads the retain repo as a push source, and
`preflight_push_retained` fetches the upstream tip into it for an
ancestry check. Holding a lock across those network operations would be
wrong. They are safe to run concurrently with a retain write because
git's object database tolerates concurrent readers and writers
(loose-object writes are atomic via tempfile + rename; per-ref pushes
and `update-ref` take per-ref locks under `.git/refs/`), and the
ancestry check uses explicit SHAs rather than `FETCH_HEAD`.

**`FETCH_HEAD` in `retained.git` is unreliable.** Every call to
`preflight_push_retained` overwrites it with whatever upstream branch
that preflight asked about. Two concurrent preflights for different
branches will trample each other's `FETCH_HEAD` without affecting
correctness of the ancestry check (which uses the fetched SHA directly,
not `FETCH_HEAD`), but consumers reading `FETCH_HEAD` in the retain
repo should not assume it means anything. The retain repo's `FETCH_HEAD`
is internal scratch.

## GC and unbounded growth

The pool does not auto-GC the retain repo. Every `retain_commits` call
adds a ref (and possibly new objects); `drop_retained` removes the ref
but does not pack or prune the objects. Long-running pools accumulate
unreachable objects indefinitely.

Operators should periodically run

```bash
git -C <pool>/<name>/retained.git gc --prune=now
```

against quiescent pools. This is safe to run while the pool is otherwise
idle for retain operations; concurrent retain pushes during `gc` are
not coordinated and may race.

**Design gap.** No `RepoPool::gc_retained()` method exists today. A
caller wanting to run GC has to shell out, and there's no advisory
locking against in-flight retain operations. This is a known follow-up:
either expose an operator-callable method that takes the pool lock for
the duration, or accept that retain GC is a manual operator task and
document it explicitly in the operator playbook.

## Anchor interaction

The pool anchor (`<repo_dir>/anchor`) is the template's HEAD at the time
of the first `allocate`. Every released clone must contain the anchor;
clones from a different pool's template don't, and `release` rejects
them.

Retained commits **do not interact with the anchor.** The anchor lives
on a single file outside `retained.git/`, and retain_commits never
touches it. A clone allocated via the retain hit path is `clone_local`'d
from the template (so it contains the template's HEAD, which is the
anchor in the common case) and then advanced to the retained SHA via
`reset_to`. The anchor commit is still in the clone's object database;
the anchor check passes on release.

If the template's HEAD ever moves *backwards* between first-allocate
and retain-hit-allocate such that the anchor commit is no longer the
template HEAD, the retain hit path still works — `clone_local` brings
all template objects across, anchor included, regardless of where
template HEAD currently points.

## Tradeoffs and alternatives considered

### Why a bare repo (not packed objects in the template)?

We considered pushing retained refs into the template repository
directly (e.g. `refs/retained/...` on the template). Rejected:

- The template is treated as a read-mostly mirror. `init` and
  `ensure_branch` write to it; nothing else should. Adding a write path
  for every release blurs that invariant.
- A `git fetch` from the template into a fresh clone would also pull
  retained refs in by default unless we filter, which would leak job
  WIP into every newly-allocated slot.
- Template GC pressure would couple to retain churn. With a separate
  repo, the operator can `gc` retain aggressively without touching the
  template's pack files.

### Why ref-namespaced (not git tags)?

Tags would have given a flatter structure (`refs/tags/<ns>-<sha>`) and
gotten us `git push --tags` integration for free. Rejected:

- Tags are conventionally signed/annotated and have semantic weight
  (releases). Using them as a job-internal anchor invites confusion if
  the retain repo is ever inspected.
- Tag namespacing via prefix (`<ns>-<sha>`) loses the directory-style
  grouping `for-each-ref refs/retained/<ns>/` gives us — listing one
  job's retained SHAs becomes a substring filter rather than a prefix
  walk.
- `git update-ref -d refs/retained/<ns>/<sha>` is the same primitive as
  branch deletion; tag deletion is a separate code path
  (`git tag -d`). Using regular refs keeps `drop_retained` uniform.

### Why per-namespace cleanup (not TTL)?

We considered timestamping refs and letting a sweeper drop entries
older than N hours. Rejected: jobs have explicit teardown points
(Merged / Abandoned / NoChanges in council-skookum's PR workflow), and
those teardowns are the natural moment to drop retained refs. A TTL
sweeper would either be too aggressive (dropping refs a long-running
job still needs) or too lax (letting abandoned jobs accumulate for
hours). Explicit `drop_retained(namespace)` puts the lifecycle in the
caller's hands, where the caller already knows when the job is done.

## Source pointers

All retain machinery lives in `src/lib.rs`:

- `retain_repo_path` — path helper.
- `retain_commits` — push SHAs from a clone into the retain repo.
- `drop_retained_refs` — delete a namespace's refs.
- `materialize_allocation` — the retain hit path in `allocate`.
- `RepoPool::retain_commits`, `RepoPool::drop_retained`,
  `RepoPool::preflight_push_retained`,
  `RepoPool::push_retained_to_upstream` — the public surface.

Test coverage lives at the bottom of the same file:

- `retain_commits_copies_objects_into_retain_repo`
- `retain_commits_is_idempotent`
- `retain_commits_skips_missing_shas_gracefully`
- `retain_commits_empty_list_is_noop`
- `retain_commits_propagates_has_commit_io_error_on_clone_dir`
- `retain_commits_still_skips_genuinely_absent_sha`
- `allocate_uses_retained_git_for_wip_sha`
- `drop_retained_refs_removes_namespace_refs`
- `drop_retained_refs_is_noop_when_empty`
- `preflight_push_retained_*` and `push_retained_to_upstream_*`
  (preflight/push primitives).
