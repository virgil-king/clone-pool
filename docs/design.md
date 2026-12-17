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
2. **Read retained work by sha.** A commit retained in the pool, or
   recorded as a merge, can be read with its full history by anyone
   holding its id, without knowing in advance which commits will be
   needed. Upstream commits the pool has fetched are readable the same
   way until a garbage collection (see
   [Garbage collection](#garbage-collection)).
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
    ├── pool.git/           # the mirror: the pool's shared object store
    ├── clones/             # recycled clones, numbered 0, 1, 2, ...
    ├── allocated/          # one JSON record per live allocation
    ├── anchor              # commit every released clone must contain
    ├── lock                # pool lock
    └── retained.lock       # retain lock
```

While the mirror is first being built it lives at `pool.git.tmp/`. Callers
reach all of this through opaque handles (`Pool`, `RepoPool`,
`AllocatedClone`); the paths a handle exposes (`RepoPool::root`,
`RepoPool::source_path`) are for reading and diagnostics. Every path
clone-pool hands to git on its own account is absolute, because it runs git
in many directories — a clone, a quarantine, the mirror — and a relative
path would name a different place from each. A handle keeps its root, a
clone handle its clone's path, and a bound handle a local upstream path as
absolute paths, made from relative ones against the current directory when
the handle is opened, allocated, adopted, bound or read back from a
serialized form. A local source given to `RepoPool::init` and a local
remote given to a push are made absolute the same way; a URL is kept as
given. The mirror's path is made absolute wherever it is handed to git.
`AllocatedClone::fetch` is a pass-through to `git fetch` in the clone and
hands its remote over as given. A pool directory that holds `template/`
or `retained.git/` — clone-pool's legacy two-repo layout — is refused by
`RepoPool::init`, with an error telling the operator to delete it and
initialize again.

### Git environment

Git gives environment variables such as `GIT_DIR` and `GIT_WORK_TREE`
precedence over the working directory. A hook can export both, so even a
reset run inside an allocated clone could target the hook's checkout.
Every Git command clears inherited repository selectors, including index,
object store and ref overrides, before applying any fetch quarantine.
Global and command-line configuration still supply credential helpers,
URL rewrites and hook settings.

## The mirror

`pool.git/` is one non-shallow bare repository per pool. It holds:

- upstream's history, fetched as it is needed;
- branch labels (`refs/heads/<branch>`), and the tracking ref
  `refs/remotes/origin/<branch>` for the branch the pool was initialized
  with;
- retained work, under `refs/retained/wip/…` (see
  [Retention](#retention));
- the merge ledger, under `refs/retained/merged/<sha>` (see
  [The merge ledger](#the-merge-ledger)).

Because it is never shallow, every commit it holds carries its whole
history.

The mirror is built into `pool.git.tmp/` and renamed into place, so a
crash during the first build never leaves a half-formed `pool.git/` that
a later call would take for a ready pool. It is configured with
`gc.auto=0` and `maintenance.auto=false`: an automatic repack or
maintenance job rewrites files inside the object store, and fresh clones
hard-link that store while other work runs, so a file changing mid-copy
would fail the clone. clone-pool never runs `gc`, `prune` or `repack`
itself. It also refuses pushes; see
[Present means complete](#present-means-complete).

A branch label records that a branch has landed. It is set when the
branch first lands and never advanced. `ensure_branch` never reads it as
the answer to "where is this branch now"; it asks upstream. Allocation
asks upstream first and falls back to the label only when upstream no
longer has the branch. An unbound `RepoPool::resolve` reads it
first. See [Names and commits](#names-and-commits).

### Present means complete

The mirror keeps one invariant: **a commit that clone-pool put in the
mirror is complete** — its trees, blobs and ancestors are all there. Three
rules keep it:

- **Every fetch into the mirror is quarantined** (`quarantined_fetch`).
  The fetch lands in a fresh directory outside the object store, with the
  store as a read-only alternate, as a single pack. The history of each
  commit the fetch was for is then walked (`rev-list --objects`, down to
  what existing refs already reach) and must be complete. Only then are
  the new objects moved into the store, each pack's index last. A move is
  a hard link followed by an unlink, so a file already in the store is
  never replaced: a fresh clone may be hard-linking it at that moment.
  This holds for fetches from upstream as well as from callers' clones:
  an upstream can be complete on one branch and shallow on another, so no
  source is trusted. A fetch that fails, is refused or is killed partway
  leaves nothing in the store, and the store never holds a file still
  being written. A quarantine left by a process that died is swept by the
  next fetch. The one exception is the first fetch, into a directory no
  one can see until it is published.
- **clone-pool only fetches into the mirror.** Objects arrive from
  upstream by sha, or from a caller's clone when retaining. A shallow
  source clone is deepened first (`ensure_source_complete`), and an import
  fails if the clone is still shallow afterwards, so the mirror's
  completeness never depends on how a caller's clone was made.
- **The mirror refuses pushes.** A clone's `origin` remote is the mirror
  (see [Clones](#clones)), and a push would write it outside these rules:
  its objects would skip the quarantine, and it could move a branch label
  or `HEAD`. Two settings in the mirror's config make `git receive-pack`
  refuse every push, to `origin` or to the mirror's path:
  `receive.maxInputSize=1` aborts the unpack of any pushed pack before
  receive-pack moves it out of its own quarantine, and
  `receive.hideRefs=refs` hides every ref, so an update to one (including
  a delete, which carries no pack) is rejected. Hidden refs alone are not
  enough: on git before 2.36, receive-pack moves a rejected push's objects
  into the store. A refused push leaves the mirror's refs
  and objects as they were; while it runs, receive-pack creates and
  removes its quarantine directory inside `objects/`. The refusal is
  mirror config rather than a `pre-receive` hook because receive-pack
  runs with the pusher's own git config, where a global `core.hooksPath`
  would skip a hook in the mirror. The mirror is built with both
  settings, and each allocation restores them, under the pool lock, on a
  mirror that lacks them. Work reaches upstream through
  [Pushing](#pushing), which pushes from the mirror, never into it.

No fetch into the mirror writes `FETCH_HEAD`, and no code reads it: a
fetch by sha names the commit it wants, and a ref, where one is needed, is
written afterwards. Some fetches into callers' clones write their own
`FETCH_HEAD`, which clone-pool never reads.

## Names and commits

Two resolvers turn a branch, tag, `HEAD`, or full or abbreviated commit id
into a commit. They differ in where they look first.

**`RepoPool::resolve` looks locally first.**

1. If the mirror already resolves the input — a commit id it holds, or a
   name it has a label for — that is the answer. A branch name
   therefore resolves to its label, which can trail upstream
   indefinitely.
2. Otherwise upstream is asked what the input names (`ls-remote`: a
   branch, then a tag, then other refs, annotated tags peeled), and
   exactly that commit is fetched by sha.
3. Otherwise a full id is fetched by sha, where the server allows that.
4. Otherwise the history behind every branch and tag upstream advertises
   is fetched and the input matched against it. This is how an
   abbreviated id the mirror does not hold resolves, since an abbreviation
   can never be sent over the wire; it also catches a full id the server
   will not serve directly. Any commit
   upstream publishes therefore resolves, whether or not it sits at a
   branch tip.

**Allocation asks upstream first.** Allocation serves a full commit id the
mirror holds straight from the mirror. Every other input — a name, or an
abbreviated id, since a short hex string is a branch or tag first and a
commit prefix second, as in git itself — goes to upstream first:

1. If upstream names it, that commit is used, fetched by sha if the
   mirror lacks it. So `allocate(dest, "main")` gets upstream's current
   tip.
2. Otherwise it is matched against the mirror. This is where a branch
   upstream has deleted still resolves, to its stale label, rather than
   failing; only `ensure_branch` reports a deleted branch as an error.
3. Otherwise it is resolved as in steps 3–4 above.

Allocating by any name or abbreviated id therefore needs upstream
reachable, even for a commit the pool already holds.

**`RepoPool::ensure_branch`** is the call for upstream's current tip: it
always asks upstream, fetches the tip by sha if the mirror lacks it, and
creates the label only if absent, with compare-and-swap. A branch deleted
upstream is an error, not its last recorded tip.

A refspec that resolves nowhere is `CloneError::UnresolvableRef`, which
clone-pool reports as terminal. When upstream could not be asked,
the failure is retryable instead, since nothing established that the
commit is absent.

### Bound upstreams

`RepoPool::with_upstream(url)` returns a handle whose upstream
operations — resolving names, fetching history, fast-forward preflight,
pushing — go to `url` instead of the mirror's `origin`, while sharing the
pool's storage: the mirror, retained refs, locks, slots and allocation
records. This lets one pool serve several sources of the same history,
such as a fork and its parent, without a second copy of the objects.

A ref in the mirror never answers for a bound handle's source:

- `resolve` and `ensure_branch` ask the source first
  whether the input names a ref there, every time, and only then match it
  against the mirror's objects. They need the source reachable even for a
  commit the mirror holds. A source branch named like a commit prefix
  wins over the prefix, as in git.
- Allocation and `AllocatedClone::reuse_at` serve the full id of a commit
  the mirror holds without asking the source.
- A bound `ensure_branch` is `resolve`: it creates no label, and accepts
  any ref the source has.

Commits a bound handle fetches land in the shared mirror through the same
quarantine and write no ref. Clones a bound handle allocates or adopts
keep the binding, and so does the handle when serialized: an unbound
handle serializes as its umbrella path, a bound one as an object holding
`root` and `upstream`.

## Clones

### Allocating

`RepoPool::allocate(dest, commit)` gives the caller a clone at `dest`
checked out at `commit`. Allocation has two phases:

1. **Claim**, under the pool lock: make sure the mirror refuses pushes
   (see [Present means complete](#present-means-complete)); on a pool's
   first allocation, write the anchor; reserve `dest`; write the
   allocation record; then rename a recycled slot into `dest` (preferring
   one that already contains the commit) or decide to clone fresh.

   Reserving `dest` refuses it, touching nothing, if anything exists
   there — a directory, empty or not and including a live clone, a file or
   a symlink — with `CloneError::DestinationExists`, or, where nothing is
   there, if an allocation record names it, with
   `CloneError::DestinationAllocated`. That record's clone was removed
   without a release: an allocation or `reuse_at` may still be running on
   the path, or a process that allocated or adopted the clone may still
   hold a handle, and either would run git in a new clone there (or, while
   it is still the empty reserved directory, in whatever repository
   encloses it). The pool cannot tell which (see
   [Records](#records-adoption-and-crash-recovery)), so allocation never
   replaces a record; `RepoPool::discard` gives such a path up. Otherwise
   reserving creates `dest` as an
   empty directory, and its missing parents. Creating it is the existence
   check, so no other process can slip something in between. From then on
   `dest` and its record belong to this allocation, and its failure
   cleanup, which runs under the lock for a claim failure, removes only
   those.
2. **Materialize** without the lock. [Resolve the request](#names-and-commits)
   to a full commit id in the mirror. Clone the mirror if the claim
   reserved an empty directory. Both paths fetch that exact id from the
   mirror only if the clone lacks it, then detach and reset to the id.
   A recycled branch cannot shadow a prefix at checkout. Briefly retake
   the lock to mark the record [finished](#records-adoption-and-crash-recovery).

Concurrent allocations serialize only on the claim; their resolution,
fetches and checkouts run in parallel. Once a slot is renamed into `dest`,
no other allocator can see it.

Recycling removes untracked files but keeps ignored ones, so a recycled
clone keeps its ignored build output, and with it the build cache, from
one allocation to the next. It also keeps local branches,
unretained commits, stashes and config from the previous user.
`AllocatedClone::resolve` checks the
clone's own refs first, so it can find a previous user's branch.

`AllocatedClone::reuse_at(commit)` moves a live clone to another commit in
place, for callers that want to reuse a handle without a release and
allocate. An unbound clone gives its own refs precedence, including a
previous user's branches, and can fetch missing commits from the mirror.
A bound clone uses its [bound source](#bound-upstreams) for names and
accepts full commit ids held in the clone or mirror offline. Both stage
the resolved commit, mark the record unfinished before moving `HEAD`,
and mark it finished after cleanup.

### Each clone has its own object store

A fresh clone is a plain local `git clone` of the mirror, so its `origin`
remote is the mirror. Git hard-links the mirror's object files into the
clone instead of copying them, and the clone then has an object store of
its own. It does not borrow the mirror through alternates (`--shared`).
This gives three properties:

- **A clone's commits, fetches and checkouts touch only the clone's
  store.** A push to `origin` is refused; see
  [Present means complete](#present-means-complete).
- **A clone does not depend on the mirror's garbage collection.** It
  holds its own links to every object it has.
- **Sharing is nearly free.** Hard links cost no space until the mirror
  or the clone rewrites a file, and git never rewrites an object file in
  place.

The guarantee is against *accidental* modification. A caller that
deliberately changed the permissions of a hard-linked object file in its
own clone and overwrote it would change the mirror's copy too, since they
are the same file. That case, and a caller that removes the mirror's push
refusal, are outside clone-pool's trust model; a deployment that needs to
rule them out can run callers under a separate user who cannot write the
pool's files.

A repack inside a clone replaces its links with copies, so a long-lived
clone that keeps fetching and repacking grows toward a full copy; a fresh
allocation starts again from hard links. On a filesystem without hard
links, git copies the store instead, which works but costs the full size
per clone.

### Releasing

`AllocatedClone::release` returns a clone to `clones/` as a new slot. In
one pool-lock hold, it:

1. verifies the allocation identity and checks that the clone contains
   the **anchor**, the commit at the mirror's `HEAD` at first allocation.
   This rejects a clone handed to the wrong pool before cleanup.
2. refuses a clone with uncommitted changes to tracked files;
3. resets and removes untracked files (`reset --hard`, `clean -fd`);
4. strips any `refs/retained/**` refs from the clone, so one user's
   retained refs never reach the next;
5. renames the clone into the next free slot;
6. removes the allocation record.

If reset, clean or ref removal fails, release returns an error and leaves
the allocation at its destination. Some cleanup may already have run.

The anchor check is under the lock so it cannot race the first
allocation that writes the anchor. The lock is held for as long as
`clean -fd` takes, which grows with the clone's untracked files.

### Records, adoption and crash recovery

The allocation record is written before a clone is materialized, naming
its destination, the process that allocated it and the commit asked for.
It also says whether the clone is **finished**: it is written unfinished, and
marked finished only after the clone is at its commit, as the last step
of an allocation. `reuse_at` marks it unfinished again before it moves
`HEAD`, and finished after. A process killed at any point in between
leaves a record that says so, which matters because such a clone can
hold the commit it was asked for while `HEAD` is elsewhere: a fresh
clone killed right after `git clone`, for one, sits at the mirror's
`HEAD`. A missing completion flag defaults to finished.

**Destination identity.** The pool resolves relative paths against the
current directory and follows parent symlinks before interpreting `..`.
It appends missing ordinary directory names and the final name to the
resolved parent. A dangling parent link or `..` through a missing directory
is ambiguous and fails. A symlink at the destination itself occupies the
path, even if dangling. The record and handle store the physical path.
A clone handle read back from its serialized form keeps a path that keys
its record, so a parent redirected since fails verification as it does for
a held handle, and resolves any other path the same way. The hash locates
a record. The stored path must also match. A mutating call on a handle
whose path keys no record — released, discarded, or read back from a
spelling that now resolves elsewhere or not at all — fails with an error
that says to adopt the clone again. `abandon` is the exception: with
neither record nor directory at the path, it is a no-op.

During the claim, the pool records the directory's device, inode and
creation time, updating them when a recycled slot replaces the reservation.
Allocation requires a filesystem that reports creation time because an
inode can be reused. A mutating handle must also present its allocation
token, even when a recycled directory returns to the same path. A replaced
directory or redirected parent at the recorded path fails verification.
The pool lock coordinates pool operations. Callers must keep the filesystem
layout stable during a call, including while Git runs.

**Migration.** Use one binary version per pool. Version 3 records bind the
directory and [owner](#session-ownership) to the reservation. Version 2
records have directory identity but lack verified ownership. Version 1
records cannot verify an existing directory. Before upgrading, release live clones or save their work and
move them aside with all users stopped. For a missing clone with a matching
absolute physical key, `discard` or scoped reclaim can clear the record.
Inspect relative or aliased records offline and archive the corresponding
JSON outside `allocated/` after accounting for the clone. The same manual
check applies if a crash interrupts the identity write after creation or
rename. The pool never infers ownership from the directory it finds.
Reconstruct a serialized handle lacking a token with `adopt` against a
verified allocation.

**Ownership.** The record identifies the allocation.
The process it names is there for diagnostics; nothing asks whether it is
alive. A clone routinely outlives that process: `adopt` exists to carry a
clone from one process to another, a caller may drop its handle and adopt
the path again after a restart, and `clone-pool acquire` exits as soon as
the clone is made. Only the caller knows whether a clone is still in use,
so the pool frees a path only when a caller says so: by releasing or
discarding the clone, or by reclaiming a subtree it vouches for. Nor does
the record give one holder exclusive use: two handles to one clone, in one
process or two, can both run git in it, and keeping them apart is the
caller's job.

The record makes these things possible:

- **`RepoPool::adopt(path)`** rebuilds a handle for a clone allocated
  earlier, for callers that persisted only the path. It refuses a path
  with no matching record, since the handle's destructive methods would
  otherwise act on an unrelated directory, and refuses an unfinished
  clone with `CloneError::UnfinishedAllocation`. A caller that gets that
  error discards the clone and allocates the path again.
- **`RepoPool::reclaim_in(scope)`** resolves the scope itself, including
  symlinks, and compares whole path components with the recorded physical
  destinations. A link inside a session directory pointing outside it
  cannot bring the target into the session's sweep. Passing that link as
  the scope explicitly selects its target. A missing scope can still match
  vanished clones. The caller must ensure the entire selected subtree is
  idle, including allocations and `reuse_at` operations.
  Reclaim discards tracked edits and applies the same reset, clean and
  clone-local ref removal as [release](#releasing). If any step fails,
  reclaim removes the clone without creating a slot. The mirror's retained
  refs and merge ledger are unchanged. Reclaim also removes verified
  unfinished directories and those missing `.git`, and drops records for
  missing clones. A redirected Git worktree or ambiguous identity stops the pass
  with the affected record intact. Earlier records may have been processed.
- **`RepoPool::discard(path)`** throws away a clone that cannot be
  released (unfinished, too broken for git, or already removed): under
  the pool lock it removes the verified directory, then the record, so
  the path can be allocated again at once. Removing only the directory
  would leave a record that still reserves the path. It refuses a path
  the pool holds no record for, and keeps nothing: no slot, no check for
  uncommitted work. The CLI's `abandon` runs it.
- **A failed allocation** puts a recycled slot back into `clones/`, or
  removes a fresh clone's partial destination, and drops its record. The
  record carries a token naming the allocation that wrote it, and that
  cleanup, like the final mark that the allocation finished, retakes the
  pool lock and acts only while the record still carries it: a path
  discarded and allocated again meanwhile belongs to the new
  allocation.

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
- **`RepoPool::stage_retained_commit`** (also
  `AllocatedClone::stage_retained_commit`) brings a commit the mirror
  holds into a live clone, for a caller that needs it there.
- **`AllocatedClone::stage_retained_namespace(namespace)`** brings every
  commit retained under a namespace, nested namespaces included, into a live
  clone with its retained ref, so whoever works there can read any of them
  by sha. Calling it again follows the namespace: new commits arrive and
  dropped refs go. Release, scoped reclaim and `reuse_at` strip these
  refs with the others.
- **`RepoPool::retain_has_commit`** and
  **`RepoPool::retain_reachable_in_namespace`** are read-only checks:
  whether the mirror holds an object, and whether a given namespace
  anchors it.

Nothing drops a namespace on its own: there is no expiry and no sweep for
namespaces whose owner is gone. Dropping is the caller's job, at its own
teardown points.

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
it is fetched by sha from upstream (or the bound source) first; if it
still cannot be landed, the call fails rather than writing a ref to a
missing object. Recording the same sha again is a no-op, so a caller that
retries after a crash is safe. The CLI's `push` records every commit it
lands on any upstream branch, topic branches included, so an entry means
upstream received the commit, not that it reached a default branch.

## Pushing

The push primitives move retained commits from the mirror to a remote
without allocating a clone. They may fetch upstream's current tips into
the mirror, through the quarantine, but write no ref there.

- **`preflight_push_retained(sha, branch)`** snapshots upstream's tip and
  reports whether `sha` would land as a fast-forward. It is advisory:
  upstream can move before the push.
- **`push_retained_to_upstream(sha, branch, expected)`** checks
  fast-forward ancestry itself, then pushes with a lease
  (`--force-with-lease`), a compare-and-swap on the tip the preflight saw.
  The outcome is `Pushed`, `AlreadyAtTip`, `LeaseStale` (re-preflight and
  retry), `NotFastForward` (terminal: rebase first), `TargetBranchMissing`
  or `OtherGitError`.
- **`push_retained_branch_to_remote`** creates a branch on any remote,
  such as a fork; `force_push_retained_branch_to_remote` moves one.
- **`upstream_tip` and `ensure_upstream_branch`** read and create branches
  on upstream; **`upstream_url`** names the upstream itself, the target to
  give `push_retained_branch_to_remote` to create a branch there.

The CLI's `push` composes these: a preflight, then a create when the branch
is missing or a leased fast-forward when it exists, then `record_merged` once
upstream holds the commit.

## Concurrency

clone-pool coordinates with git's own ref transactions where it can, and
with two file locks where it must.

- **Ref writes.** A new label is created with a compare-and-swap
  (`reftxn::create_ref`): it is written only if absent, and a loser reads
  the winner's value instead of overwriting it. Retention and ledger refs
  are written unconditionally, which is safe because each is named by the
  sha it points at, so every writer writes the same value. A namespace's
  refs are deleted in one all-or-nothing transaction. These go through
  `git update-ref --stdin` (`reftxn`). The mirror's first build, removal
  of clone-local retained refs, and checkouts use plain git
  commands.
- **The pool lock** (`lock`) serializes moving clone directories in and
  out of `clones/`, which no git transaction can express: allocation's
  claim, release, `clean`, reclamation, putting a slot back after
  a failed allocation, `reuse_at`'s anchor check, and the first build of
  the mirror.
- **The retain lock** (`retained.lock`) serializes the ref writes of
  retaining and borrowing with dropping. A drop lists a namespace and then
  deletes the list, and a transaction cannot stop a ref being added
  between the two. `retain_commits` deepens and imports with no lock held
  and takes the lock only to write refs. The ledger takes neither lock:
  its entries are named by their own sha, written once, and never dropped.
- **No network under a lock, except the first build.** Anything that
  needs upstream resolves it to a commit id first, and only then takes a
  lock for the local, fast part. The one exception is the mirror's first
  build, which fetches from upstream under the pool lock; nothing else can
  use the pool until a mirror exists.

The two locks never nest, so they cannot deadlock. Session ownership
uses a third lock. Acquisition takes the pool lock first, then the
session lock. Listing releases each pool lock before pruning the index.

## Garbage collection

clone-pool never collects garbage, and the mirror's `gc.auto=0` keeps git
from doing it implicitly. An operator can run
`git -C <name>/pool.git gc --prune=now`. It keeps every object reachable
from a branch label, the tracking ref, or a retained or ledger ref, and
deletes everything else. That includes the objects of dropped namespaces,
but also every upstream commit the pool fetched by sha that no label
reaches. Those are fetched again on demand, or lost if upstream no longer
serves them (a force-pushed branch, a pull-request head fetched by id).

Run it only while the pool is quiescent: several operations land objects
before a ref names them (retaining, recording a merge, resolving an unseen
commit, allocating), and a prune between the two steps can delete an
object a ref is about to name. clone-pool does not coordinate with an
external `gc`. Since clones hold hard links to the mirror's objects, a
collection frees only what no live clone still links to, and disk use can
rise right after one, while clones still link the old packs.

## Errors

Every fallible public call returns `CloneError`, which has these variants:

- `UnresolvableRef` — a commit-ish that cannot resolve, locally or from
  upstream. Terminal: the same input will never succeed.
- `UnfinishedAllocation` — `adopt` found a clone whose allocation or
  `reuse_at` did not finish (see
  [Records](#records-adoption-and-crash-recovery)). Terminal.
- `DestinationExists` — `allocate` was given a path where something
  already exists (see [Allocating](#allocating)). Terminal.
- `DestinationAllocated` — `allocate` was given a path where nothing
  exists but which an allocation record still reserves. Terminal until a
  caller that knows nothing uses the path discards or reclaims it.
- `Other` — everything else. Not known to be terminal;
  `CloneError::is_retryable` reports `true`, which means a retry is not
  ruled out, not that it will succeed.

Probes never conclude "permanently absent" from a failure. `reachable` and
the ref-existence checks behind it turn only a definite "no such ref" into
`NotHeld` or `false`, and propagate anything else — a failed subprocess,
unexpected output, an I/O error — as an error. The resolvers treat a
failed local lookup as "not known locally" and go on to ask upstream.

## Session ownership

A session ID labels a caller across processes. It contains 1–250 ASCII
letters, digits, underscores or hyphens and cannot start with a hyphen.
The ID is a coordination aid among trusted callers. Anyone with access
can supply it. Release and the anonymous recovery APIs enforce the owner. Callers must
independently ensure that a clone is theirs to edit, discard or reclaim.

A scratch worker can journal the handle returned by `allocate`, then
use `release_discarding_changes` to recycle it or `abandon` to remove
a broken allocation. Both check the original token and anonymous owner
under the pool lock. If a crash precedes journaling, a caller with an
exclusive destination can use `adopt_anonymous` or `discard_anonymous`.
Path-based recovery selects the current allocation, so a delayed release
must use its original handle.

`RepoPool::allocate_for_session` validates the ID before allocation.
Under the pool lock it publishes an entry in `<state>/<id>.json` with the
physical pool and destination paths and a fresh token. It then reserves
the destination with that token and owner. A failed index write leaves
the path free. Interruption between writes leaves a stale index entry.
Once reserved, a verified unfinished clone remains visible for recovery
with `abandon`. See [crash recovery](#records-adoption-and-crash-recovery)
for missing or unverifiable directories.

`AllocatedClone::release_for_session` verifies the handle token, directory
and owner under the pool lock before cleanup. Plain `release` requires
an explicitly anonymous allocation. A matching owner can release even
if the index was lost. After release, abandonment or reclaim, a stale
index entry cannot confer ownership of a new clone at the same path.

`list_ownership` reads a snapshot and checks each entry against the
allocation under its pool lock. It prunes missing and stale entries by
removing only exact matches from the latest index. Writers serialize
on `<id>.lock` and atomically replace the JSON with a synced file from
the same directory. A malformed index raises an error. Preserve it for
inspection and recover known clones using their allocation records.
`record_ownership` can rebuild a missing entry for the verified owner.
`clear_ownership` prunes stale entries and refuses to hide a live clone.
The token is internal to the index. The public listing keeps its path,
repository, commit and timestamp fields.

Before upgrading, resolve outstanding sessions with the matching binary.
Tokenless index entries are pruned on read. An allocation with unknown
ownership (including version 2) refuses both forms of release. Save work
and use `abandon` for verified idle clones. The [agent plugin](../plugin/README.md)
uses the same listing for its Stop hooks.
