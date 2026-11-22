# clone-pool design

This document explains how clone-pool works and why: what it stores, how
objects get in, how clones are handed out and taken back, how work
survives a release, and what callers can rely on under concurrency and
failure. It describes the code as it is. For orientation, commands, and
library usage, see the [README](../README.md); for the contract of each
function, see the rustdoc in `src/`.

## Goals

clone-pool hands out short-lived git working copies of one repository,
fast and many at a time, to callers such as build sandboxes and coding
agents. It is built around four requirements:

1. **Cheap working copies.** Allocating a clone should usually reuse a
   recycled one, build caches included, and a fresh one should cost
   little more than hard-linking objects.
2. **Read any commit by sha.** A caller holding a commit id the pool has
   seen — an upstream commit, a retained commit, a recorded merge — can
   read it with its full history, without knowing in advance which
   commits it will need.
3. **Work survives a release.** A commit made in a clone can be retained
   in the pool before the clone is recycled, and found again by sha.
4. **Callers never run git themselves.** When an internal git detail
   would leak to a caller (a shallow source, a missing object), the
   library fixes it rather than documenting a workaround.

## Layout

A pool directory holds one umbrella directory per repository:

```
<pool-dir>/
└── <name>/
    ├── pool.git/       # the mirror: the pool's one object store
    ├── clones/         # recycled clones, numbered 0, 1, 2, ...
    ├── allocated/      # one JSON record per live allocation
    ├── tip-<key>/      # read-only tip worktrees of the mirror
    ├── anchor          # commit every released clone must contain
    ├── lock            # pool lock
    └── retained.lock   # retain lock
```

Nothing outside the library reads these paths; callers hold opaque
handles (`Pool`, `RepoPool`, `AllocatedClone`). A directory in an older
two-repo layout (a `template/` checkout or a `retained.git/`) is refused
by `RepoPool::init` with an error telling the operator to delete it and
initialize again. There is no migration.

## The mirror

`pool.git/` is one non-shallow bare repository per pool. It holds:

- upstream's branch tips, fetched as they are needed;
- retained work, under `refs/retained/wip/…` (see
  [Retention](#retention));
- the merge ledger, under `refs/retained/merged/<sha>` (see
  [The merge ledger](#the-merge-ledger)).

Because it is one store and it is never shallow, every commit it holds
carries its whole history, and a reader can look at any of them by sha.

The mirror is built into a temporary directory and renamed into place, so
a crash during the first build never leaves a half-formed `pool.git/`
that a later call would take for a ready pool. It is configured with
`gc.auto=0`: an automatic repack could otherwise prune objects that are
on their way in but not yet named by a ref (see
[Garbage collection](#garbage-collection)).

The mirror's own branch labels (`refs/heads/<branch>`) are bookkeeping.
They record that a branch has landed, and are never read back as the
answer to "where is this branch now"; that question always goes to
upstream (see [Names and commits](#names-and-commits)).

### Present means complete

The mirror keeps one invariant: **any commit it holds is complete** —
its trees, blobs and ancestors are all there. Two rules keep it:

- **Every fetch into the mirror is quarantined** (`quarantined_fetch`).
  The fetch lands in a fresh directory outside the object store, with the
  store as a read-only alternate, as a single pack. The history of each
  commit the fetch was for is then walked (`rev-list --objects`, down to
  what existing refs already reach) and must be complete. Only then are
  the new objects moved into the store, by atomic renames with each pack's
  index last. This holds for fetches from upstream as well as from
  callers' clones: an upstream can be complete on one branch and shallow
  on another, so no source is trusted. A fetch that fails, is refused or
  is killed partway leaves nothing in the store, and the store never holds
  a file still being written, which matters because fresh clones copy it
  by hard links while other work runs. A quarantine left by a process
  that died is swept by the next fetch. The one exception is the first
  fetch, into a directory no one can see until it is published.
- **Nothing pushes into the mirror.** Objects arrive only by fetch: from
  upstream by sha, or from a caller's clone when retaining. A shallow
  source clone is deepened first (`ensure_source_complete`), so the
  mirror's completeness never depends on how a caller's clone was made.

No code reads or writes `FETCH_HEAD`. A fetch by sha names the commit it
wants, and a ref, where one is needed, is written afterwards in a
separate transaction.

## Names and commits

`RepoPool::resolve` turns a branch, tag, `HEAD`, or full or abbreviated
commit id into a commit.

- **A name** — branch, tag, `HEAD` — resolves locally if the mirror
  knows it. Otherwise upstream is asked what it names (`ls-remote`), and
  exactly that commit is fetched by sha.
- **A commit id** resolves locally if the mirror holds it. A full id the
  mirror lacks is fetched by sha where the server allows that; an
  abbreviated id can never be sent over the wire, so for one (or a full id
  the server will not serve directly) the history behind every branch and
  tag upstream advertises is fetched, and the id matched against that.
  Any commit upstream publishes therefore resolves, whether or not it sits
  at a branch tip.
- **A short hex string** is a branch or tag first and a commit prefix
  second, as in git itself. So allocating at an abbreviated id asks
  upstream first, and needs upstream reachable even for a commit only the
  pool holds; a full id needs no such check.

A branch name the mirror already knows resolves to its label, which is set
when the branch first lands and never advanced, so an unbound `resolve` of
a branch can trail upstream indefinitely. `RepoPool::ensure_branch` is the
call for upstream's current tip: it always asks upstream, fetches the tip
by sha if the mirror lacks it, and creates the label only if absent, with
compare-and-swap. A branch deleted upstream is an error, not its last
recorded tip.

A refspec that resolves nowhere is `CloneError::UnresolvableRef`, the one
error clone-pool reports as terminal. When upstream could not be asked,
the failure is retryable instead, since nothing established that the
commit is absent.

### Bound upstreams

`RepoPool::with_upstream(url)` returns a handle whose upstream
operations — resolving names, fetching history, fast-forward preflight,
pushing — go to `url` instead of the mirror's `origin`, while sharing the
pool's storage: the mirror, retained refs, locks, slots and allocation
records. This lets one pool serve several sources of the same history,
such as a fork and its parent, without a second copy of the objects.

A bound handle never lets a name in the mirror answer for its source:

- branch and tag names, and `HEAD`, are asked of the source on every
  call;
- a commit id is matched against objects only, never against ref names,
  so a branch that happens to be named like a commit id cannot be
  mistaken for one;
- the full id of a commit the mirror already holds is served without
  asking the source at all.

Commits a bound handle fetches land in the shared mirror through the same
quarantine and write no ref. Clones a bound handle allocates or adopts
keep the binding, and so does the handle when serialized: an unbound
handle serializes as its umbrella path, a bound one as an object holding
`root` and `upstream`.

## Clones

### Allocating

`RepoPool::allocate(dest, commit)` gives the caller a clone at `dest`
checked out at `commit`. It has two phases:

1. **Claim**, under the pool lock: write the anchor on a pool's first
   allocation, write the allocation record that reserves `dest`, and
   either rename a recycled slot into `dest` or decide to clone fresh.
2. **Materialize**, with no lock held: bring the commit into the clone
   (from the mirror, which is local and fast) and check it out, or make a
   fresh clone of the mirror.

Concurrent allocations serialize only on the claim; their fetches and
checkouts run in parallel. Once a slot is renamed into `dest`, no other
allocator can see it.

Release removes untracked files but keeps ignored ones, so a recycled
clone keeps its ignored build output, and with it the build cache, from
one allocation to the next.
`AllocatedClone::reuse_at(commit)` moves a live clone to another commit in
place, for callers that want to reuse a handle without a release and
allocate.

### Each clone has its own object store

A fresh clone is a plain local `git clone` of the mirror: git hard-links
the mirror's object files into the clone instead of copying them, and the
clone then has an object store of its own. It does not borrow the mirror
through alternates (`--shared`). This gives three properties:

- **A clone's git operations never write the mirror.** Commits, fetches
  and checkouts in a clone touch only the clone's store.
- **A clone does not depend on the mirror's garbage collection.** It
  holds its own links to every object it has.
- **Sharing is nearly free.** Hard links cost no space until the mirror
  or the clone rewrites a file, and git never rewrites an object file in
  place.

The guarantee is against *accidental* modification. A caller that
deliberately changed the permissions of a hard-linked object file in its
own clone and overwrote it would change the mirror's copy too, since they
are the same file. That case is outside clone-pool's trust model; a
deployment that needs to rule it out can run callers under a separate
user who cannot write the pool's files. A repack inside a clone replaces
its links with copies, so long-lived clones that repack grow toward a
full copy each.

Hard links require the clones and the pool to be on one filesystem.

### Releasing

`AllocatedClone::release` returns a clone to `clones/` as a new slot. In
one pool-lock hold, it:

1. checks the **anchor**: the clone must contain the commit recorded at
   the pool's first allocation, so a clone handed to the wrong pool is
   rejected before anything touches it;
2. refuses a clone with uncommitted changes to tracked files;
3. resets and removes untracked files (`reset --hard`, `clean -fd`);
4. renames the clone into the next free slot;
5. removes the allocation record.

The anchor check is under the lock so it cannot race the first
allocation that writes the anchor. The lock is held for as long as
`clean -fd` takes, which grows with the clone's untracked files.

### Records, adoption and crash recovery

The allocation record is written before a clone is materialized, naming
its destination and the owning process. It makes three things possible:

- **`RepoPool::adopt(path)`** rebuilds a handle for a clone allocated
  earlier, for callers that persisted only the path. It refuses a path
  with no matching record, since the handle's destructive methods would
  otherwise act on an unrelated directory. Paths are normalized
  lexically, so relative and absolute spellings match; symlinks are not
  resolved.
- **`RepoPool::reclaim_orphans_in(scope)`** recovers clones whose owning
  process is dead and whose destination lies under `scope`: a valid clone
  is cleaned and recycled, a half-formed one is removed, and a record
  whose clone is gone is dropped. There is deliberately no unscoped
  variant: a workflow can outlive the process that started it, so process
  liveness is only a safe signal for a subtree the caller knows is dead.
- **A failed allocation** removes its partial destination and its record
  before returning.

### Eviction

Recycled slots are not evicted automatically. Their number is bounded by
the peak of concurrent allocations, since an allocation consumes a slot
and a release creates one; when load drops for good, `RepoPool::clean`
removes them.

## Retention

A commit made in a clone lives only in that clone's store until it is
retained. Retaining it copies it into the mirror and names it with a ref,
so it survives the clone being recycled and can be allocated or read by
sha later.

- **`RepoPool::retain_commits(clone, namespace, shas)`** imports each sha
  the mirror lacks from the clone (deepening a shallow clone first) and
  anchors it under `namespace`. A sha the clone does not have is skipped,
  so a stale list cannot break a release.
- **`RepoPool::retain_borrowed(namespace, sha)`** anchors a sha the
  mirror already holds under another namespace, with no clone and no
  transfer. A caller building on a commit someone else retained takes its
  own anchor this way, so the other owner dropping its namespace cannot
  take the commit away.
- **`RepoPool::drop_retained(namespace)`** removes every ref under
  `namespace` in one transaction: all of them go, or none do and the error
  says which could not. The objects stay until a garbage collection.
- **`AllocatedClone::stage_retained_commit(sha)`** brings a commit the
  mirror holds into a live clone, for a caller that needs it there.

### Namespaces and ref names

A namespace is chosen by the caller and may be hierarchical
(`"proj-a/pr-3"`). Each component is stored with a terminating `,`, and a
literal `,` inside a component is doubled:

```
refs/retained/wip/proj-a,/pr-3,/<sha>
refs/retained/merged/<sha>
```

A commit id never contains `,`, so an encoded component and a sha leaf
come from disjoint sets: no ref path can be a prefix of another at any
depth, which git would otherwise refuse as a directory/file conflict. A
namespace therefore cannot block or collide with another namespace's ref,
however it is spelled, and the encoding round-trips. Components git
cannot put in a ref name are refused. `wip/` and `merged/` are fixed words
callers never pass, which keeps every caller namespace out of the ledger.
Namespaces are a collision-safety mechanism, not access control: any
caller can name any namespace.

### Asking whether a commit is held

`RepoPool::reachable(sha)` answers whether the pool durably holds a
commit: `Held` when a ledger entry or a retained ref points *directly* at
it, `NotHeld` otherwise — including a commit that is only an ancestor of
something retained, or an object no ref names. `NotHeld` is meant to be
treated as permanent. A failure to look (bad configuration, permissions, a
killed subprocess) is returned as an error, never folded into `NotHeld`,
so a caller can tell "could not tell" from "confirmed gone". The ledger
check is a direct lookup; the retained-ref check lists the refs under
`refs/retained/wip/`, which stays small as long as callers drop their
namespaces when done.

### The merge ledger

`RepoPool::record_merged(sha)` writes `refs/retained/merged/<sha>` for a
merge result. Ledger entries are never dropped, so a merged commit stays
readable long after whatever produced it is gone. If the commit is not in
the mirror yet — a merge commit made by a hosting service, for instance —
it is fetched by sha from upstream first; if it still cannot be landed,
the call fails rather than writing a ref to a missing object. Recording
the same sha again is a no-op, so a caller that retries after a crash is
safe.

## Pushing

The push primitives move retained commits from the mirror to a remote
without allocating a clone and without changing the mirror:

- **`preflight_push_retained(sha, branch)`** snapshots upstream's tip and
  reports whether `sha` would land as a fast-forward. It is advisory:
  upstream can move before the push.
- **`push_retained_to_upstream(sha, branch, expected)`** pushes with a
  lease (`--force-with-lease`), a compare-and-swap on the tip the
  preflight saw. Concurrent mergers each get `Pushed`, `AlreadyAtTip`,
  `LeaseStale` (re-preflight and retry) or `NotFastForward` (terminal:
  rebase first).
- **`push_retained_branch_to_remote`** creates a branch on any remote,
  such as a fork; `force_push_retained_branch_to_remote` overwrites one.
- **`upstream_tip` and `ensure_upstream_branch`** read and create branches
  on upstream.

## Tip worktrees

`RepoPool::tip_worktree(branch)` keeps a read-only linked worktree of the
mirror checked out at a branch's current upstream tip, one per branch (and
per source, for a bound handle), refreshed on each call. It shares the
mirror's object store, so only its working files cost disk. Because a
worktree writes to the store it shares, it is for reading only: a caller
that fetched inside one would bypass the quarantine. Callers that need to
work in a checkout should allocate a clone.

## Concurrency

clone-pool coordinates with git's own ref transactions where it can, and
with two file locks where it must.

- **Ref writes are transactions.** Every ref change goes through
  `git update-ref --stdin` (`reftxn`): a new ref is created only if
  absent, an update names the value it expects, and a batch applies
  completely or not at all. Concurrent writers serialize on git's per-ref
  locks, and a loser fails cleanly and reads the winner's value instead
  of overwriting it.
- **The pool lock** (`lock`) serializes moving clone directories in and
  out of `clones/`, which no git transaction can express: allocation's
  claim, release, `clean`, orphan reclamation, the first build of the
  mirror, and a tip worktree's checkout.
- **The retain lock** (`retained.lock`) serializes retaining, borrowing
  and dropping. A drop lists a namespace and then deletes the list, and a
  transaction cannot stop a ref being added between the two. The ledger
  takes neither lock: its entries are named by their own sha, written
  once, and never dropped.
- **No network under a lock.** Anything that needs upstream resolves it
  to a commit id first, and only then takes a lock for the local, fast
  part.

The two locks never nest, so they cannot deadlock. Session ownership
records (below) use a third lock that never nests with either.

## Garbage collection

clone-pool never collects garbage itself, and the mirror's `gc.auto=0`
keeps git from doing it implicitly. Retained objects stay until an
operator runs `git -C <name>/pool.git gc --prune=now`, which is safe only
while the pool is quiescent: several operations land objects before a ref
names them (retaining, recording a merge, resolving an unseen commit,
allocating), and a prune between the two steps can delete an object a
ref is about to name. Since clones hold hard links to the mirror's
objects, a collection frees only what no live clone still links to.

## Errors

Every public call returns `CloneError`, which has two variants:

- `UnresolvableRef` — a commit-ish that cannot resolve, locally or from
  upstream. Terminal: the same input will never succeed.
- `Other` — everything else. Not known to be terminal;
  `CloneError::is_retryable` reports `true`, which means a retry is not
  ruled out, not that it will succeed.

Helpers that probe git state follow one rule: a definite "it does not
exist" becomes `false`, `NotHeld` or `None`; anything else — a failed
subprocess, unexpected output, an I/O error — propagates as an error.
Nothing infers "permanently absent" from "the last probe failed".

## Session ownership

`record_ownership`, `clear_ownership` and `list_ownership` track which
clones a caller-supplied session id has acquired and not yet released,
one JSON file per session under a state directory the caller chooses.
This is separate from allocation records: a session can outlive any one
process, so process liveness cannot say whether it still owns a clone.
The CLI exposes it as `acquire --session`, `release --session` and
`sessions`, and the agent plugin builds on it to hold each coding agent
to releasing its own clones; see [`plugin/README.md`](../plugin/README.md).
