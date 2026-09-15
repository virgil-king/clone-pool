# clone-pool storage rework — closing the write-through/unified-mirror gaps

Date: 2026-09-14
Status: proposed — supersedes the implementation on `feat/write-through-read-view`
(tip `43e1e63`); keeps its architecture, replaces its mechanism.
Companion to: `2026-06-28-write-through-and-read-view.md` (the settled
architecture this doc keeps), the external review at
`curia/docs/design/2026-07-16-write-through-read-view-review.md`, and the
Codex/Claude reviews recorded on tracker issue LOCAL-17.

## Summary

Two independent reviews of `feat/write-through-read-view` agree the
unified-mirror + write-through-ledger *architecture* is sound, but found
several implementation bugs — two of them silent, permanent data
corruption — that trace back to two root causes:

1. Coordination through shared, mutable git state (`FETCH_HEAD` as an
   inter-process handoff, blind ref writes, non-transactional multi-ref
   deletes) instead of git's own atomic primitives.
2. A push-shaped ingestion path into the mirror that can inherit a
   shallow boundary from whatever's pushing into it.

This doc keeps the architecture and reworks the mechanism: git-native ref
transactions replace hand-rolled locking for every ref mutation, ingestion
becomes fetch-only with a completeness check at the import boundary, and
`reachable`/read-views split into two honestly-scoped contracts instead of
one overloaded one. It also removes the legacy two-repo layout entirely —
clone-pool ships one layout, with no migration path (see "Removed" below).

This is scoped to clone-pool internals only. The downstream curia
project-scope-retention work is explicitly out of scope; where its needs
shaped a decision here (the retention-namespace hierarchy), that's called
out inline.

## Motivation

The reviewed branch fixed individual symptoms across several rounds
without ever establishing the invariants those fixes claimed to. Both
reviews reproduced bugs against the live implementation, not just read
the code:

- Retaining a commit sourced from a shallow allocation can silently turn
  the mirror shallow — dropping ancestor history — while `record_merged`
  and `reachable` keep reporting success. This breaks the one guarantee
  the whole redesign exists to provide: full-ODB read access to any
  retained commit.
- Concurrent branch initialization can permanently misassign one branch's
  ref to a different branch's commit, because `ensure_branch` uses the
  process-shared `FETCH_HEAD` as handoff state between an unlocked fetch
  and a branch-create.
- The reserved `merged` ledger namespace can still be defeated by a
  caller-chosen namespace that nests under it, because namespace values
  and the reserved word share the same ref-path address space.
- `drop_retained_refs` can report success after only partially deleting a
  namespace's refs.
- `reachable`/`ref_reachable` collapse every git failure — bad config,
  permissions, corruption, a failed post-fetch probe — into a permanent
  "not held" verdict, and a read-view worktree can outlive the only
  retaining ref that was keeping its objects alive.

None of this is caught by the existing 161-test suite, which is itself a
gap this rework closes (see "Testing").

## Scope

- **In scope:** clone-pool's on-disk layout, ref-namespace scheme, locking
  and ref-mutation discipline, ingestion path, reachability/retention
  contracts, and the public `RepoPool` API surface those changes touch.
- **Out of scope:** curia's project-scope-retention work (separate
  branch/repo). Its stated needs (namespace hierarchy for per-project
  grouping) informed the namespace design below, but no curia-side code
  or API changes here.
- **Legacy layout: removed, not migrated.** The two-repo layout (shallow
  `template/` + separate `retained.git/`) and the `is_unified` disk-probe
  dispatch are deleted outright. `RepoPool::init` always creates today's
  `init_unified` layout; there is exactly one layout, so no operation
  needs to branch on which one it's talking to. The handful of existing
  on-disk pools in the old layout are recreated by hand (delete and let
  clone-pool rebuild); no migration code ships. This is what eliminates
  Codex finding #8 (incomplete layout routing) by construction rather
  than by patching the dispatch logic.

## Design

### 1. Ref namespace: recursive from the caller, collision-free by construction

A caller's retention namespace (e.g. `"proj-a/pr-3"`) keeps today's
hierarchical shape — split on `/`, arbitrary depth — but every namespace
component is encoded before it touches a ref path:

- Escape any literal `,` in the component by doubling it (`,` → `,,`).
- Append one unescaped trailing `,` as a terminator.

A `<sha>` leaf is always a raw, un-terminated hex string and never carries
the trailing `,`; an encoded namespace component always does. Since a real
sha can never equal an encoded component (the alphabets don't overlap —
hex digits vs. a string ending in an unescaped comma), no write's full ref
path can ever be a prefix of another's, at any depth. This was verified
directly against `git update-ref`/`git for-each-ref` (not just reasoned
about): the unmarked scheme reproduces the exact directory/file collision
Codex found (a namespace embedding another write's literal sha as one of
its own components), and the marker scheme survives the identical attack.
The escaping was separately checked to be injective — a component
containing a literal comma and two components split around one produce
distinguishable encoded paths.

Storage:

```
refs/retained/wip/<encoded-component-1>/.../<encoded-component-N>/<sha>   # caller-owned, releasable
refs/retained/merged/<sha>                                                # durable ledger
```

`wip/` and `merged/` are fixed, non-caller-controllable top-level words —
this is what keeps a caller namespace from ever colliding with the ledger,
independent of the comma-marker scheme (which solves namespace-vs-namespace
and namespace-vs-sha collisions instead).

Subtree operations are native git, not application-side filtering: `git
for-each-ref refs/retained/wip/<encoded-prefix>/` correctly matches only
refs under that prefix (verified — it does not need a trailing slash to
respect the component boundary, and does not spuriously match a sibling
prefix). "Drop everything for this owner" is one `for-each-ref` listing
plus one `update-ref --stdin` transaction, at whatever depth the caller's
namespace has.

**`wip` names a durability tier, not a caller-visible concept.** It marks
"this ref may be torn down by its owner" as opposed to `merged`'s "durable
until explicitly superseded, written only by `record_merged`." Callers
never see or pass the literal string `wip` — `retain_commits`,
`retain_borrowed`, and `drop_retained` keep taking a plain `namespace:
&str` exactly as today; the prefix is internal path-building, the same way
`MERGED_NAMESPACE` is an internal constant today. A read-view's own lease
(design point 4) is implemented as clone-pool's own use of this same
mechanism — `refs/retained/wip/readview,/<worktree-id>,/<sha>` — not a
third kind of retention.

### 2. Coordination: git-native ref transactions; `flock` only for slot scans

Every ref mutation — branch creation, `retain_commits`/`retain_borrowed`,
`record_merged`, namespace-wide drops — goes through `git update-ref
--stdin` with compare-and-swap semantics (`create` for new refs, an
expected-old-value check for updates). Multi-ref deletes submit as one
transaction, so `drop_retained` either removes every ref in a namespace or
reports the specific ref(s) it couldn't touch — never a silent partial
success. This is git's own per-ref locking doing the correctness work
instead of an application-level lock; verified directly that git refuses
a conflicting write cleanly (`fatal: ... cannot lock ref ...`, exit 128)
rather than corrupting state, which is the fallback safety net even if a
future caller's input somehow isn't fully validated.

The one remaining `flock` (today's pool lock) guards only the clone-slot
directory scan-and-rename in `allocate`/`release`/`clean_clones` — moving
directory entries between `clones/` and a caller's destination path isn't
representable as a git ref operation, so it keeps a real lock.

**Resolve-before-lock is now a blanket rule, not a per-function
convention.** Every operation that needs both network state and a local
ref write resolves the network side to a concrete OID first (via
`ls-remote` and a sha-direct fetch into a private, uniquely-named ref —
never `FETCH_HEAD`), and only then does the local, fast, lock-scoped ref
write. `RepoPool::tip_worktree` already does exactly this (ls-remote for
the authoritative sha, sha-direct fetch, never touches `refs/heads/*`) —
that's the existing correct precedent this rework generalizes to every
other entry point, rather than a new pattern. This directly fixes:

- **`ensure_branch`'s `FETCH_HEAD` race** (finding #2): it resolves via
  `ls-remote` + sha-direct fetch into a private ref, then creates the
  branch with `git update-ref --create refs/heads/<branch> <oid>` — a
  concurrent loser fails the compare-and-swap cleanly and re-reads the
  winner's value instead of silently overwriting it.
- **`read_worktree` holding the pool lock across network I/O** (Claude
  finding #9): the sha resolution happens before any lock is taken, same
  as `tip_worktree` already does.

### 3. Ingestion boundary: fetch-only, deepen-before-import

`retain_commits` stops pushing into the mirror. Every path that puts
objects into the mirror — `retain_commits`, `retain_borrowed`,
`record_merged` — does so by fetching from the source (a caller's clone
directory, or origin for a merge sha) into the mirror by OID via a
private ref, the same shape `record_merged` already uses. Before
importing a sha, the library checks whether the source clone is shallow
relative to that sha; if so it runs `git fetch --unshallow` in the source
clone first, transparently — per this repo's own design invariant
("callers never need to run git themselves... fix it inside the library
rather than documenting a git workaround for callers"), a caller is never
asked to pre-deepen their own clone.

Because nothing ever pushes into the mirror, `receive.shallowUpdate` has
nothing to defend against and is removed — not set to a safer value,
removed as a concept. This is what turns finding #1 (shallow
contamination) from "patched" into "the mechanism that caused it doesn't
exist anymore."

### 4. `reachable` and retention leases are two contracts, not one

Today `reachable` tries to answer both "did clone-pool explicitly retain
this sha" and, implicitly, "is it safe for a reader to keep using this
sha" — which is the TOCTOU in finding #6 (a read-view worktree can outlive
the retaining ref that was keeping its objects alive). Splitting them:

- **`reachable(sha)`** becomes a narrow, O(1) query: does a ref exist at
  exactly `refs/retained/{wip,merged}/**` for this sha. A direct ref
  lookup, not a `--contains` ancestry walk — which also removes finding
  #10's unbounded per-call cost (today's `git for-each-ref --contains`
  scan grows with the total ref count; a direct lookup doesn't). Any git
  failure that isn't a clean "ref doesn't exist" (bad config, permission
  error, a failed post-fetch probe) propagates as a real error instead of
  collapsing into `NotHeld` — fixing finding #5's error-collapsing and the
  detached-worktree-HEAD false negative (moot once `reachable` no longer
  needs to reason about worktree state at all — see next point).
- **`read_worktree` is self-sufficient.** It creates its own retaining ref
  — `refs/retained/wip/readview,/<worktree-id>,/<sha>` — before checking a
  sha out, using the same `retain_borrowed`-shaped mechanism a caller
  namespace uses. `remove_read_view`/`prune_read_views` drop that ref when
  the worktree goes away. Opening a read view *is* the lease; there's no
  second mechanism (a `reachable` probe) that can drift out of sync with
  it.

**Behavior change to flag explicitly:** today's `reachable` treats a sha
as held if it's an *ancestor* of some retained ref (via `--contains`); the
reworked one only recognizes a sha with a ref pointing *directly* at it.
If any caller actually depends on ancestor-reachability (as opposed to
"was this exact sha retained"), that's a real requirement to surface
during implementation, not something to silently narrow.

### 5. Symbolic refs always resolve against upstream

The mirror's local branch refs (created by `ensure_branch`) become pure
internal bookkeeping — never consulted to answer "what does `main` point
to right now." That question is always an `ls-remote` against `origin`
(the same pattern as point 2). This fixes finding #7: `RepoPool::resolve`
already documents an intentional staleness contract for already-local
refs ("returns a locally-known SHA... even if origin has advanced") — the
bug wasn't that staleness is disallowed, it's that `ensure_branch` could
*silently* hand back a stale-and-wrong answer instead of either a correct
fresh one or an honest local-cache one. After this rework, a caller
wanting the current upstream tip calls the ls-remote-backed path; a caller
using `resolve` gets the documented local-cache behavior, unchanged.

### 6. Error handling: propagate, don't collapse

General rule, applied everywhere `ref_reachable`-style helpers exist
today: a definite "the ref doesn't exist" maps to the appropriate
`false`/`NotHeld`/`None`; anything else (subprocess failure, malformed
output, an I/O error) propagates as `Err` up to the caller. No helper
infers "permanently absent" from "the last probe didn't succeed."

## Removed

- The legacy two-repo layout, `is_unified`, and the disk-probe dispatch
  in every operation that used to branch on it.
- Any migration path from legacy to unified (not needed — nothing
  migrates; existing legacy pools are deleted and rebuilt).
- `FETCH_HEAD` as inter-process handoff state anywhere in the library.
- `receive.shallowUpdate` configuration on the mirror.
- The unscoped `git for-each-ref --contains` ancestry walk in
  `reachable`.
- `RepoPool::init_unified` as a name distinct from `init` — there is one
  initializer.
- The explicit reserved-namespace check (`namespace == MERGED_NAMESPACE`)
  in `drop_retained_refs`, including its case-sensitivity bug (a
  caller-chosen namespace bypassing the guard on a case-insensitive
  filesystem) — moot once caller namespaces structurally cannot reach
  `refs/retained/merged/**` at all (point 1), so there's nothing left to
  validate against.

## Public API impact

- `RepoPool::init` takes over `init_unified`'s signature and behavior
  (`branch` required); the old shallow-template `init` and
  `ensure_pool_branch`/`shallow_clone` code paths are deleted.
- `RepoPool::is_unified`, `template_path` are deleted (nothing left to
  distinguish).
- `RepoPool::tip_worktree` is unchanged — it's the existing correct
  pattern the rest of the library now matches.
- `RepoPool::reachable`'s return value narrows from ancestor-reachability
  to exact-sha-retained, and its error type carries real failures instead
  of coercing them to `NotHeld` (see point 4's flagged behavior change).
- `RepoPool::ensure_branch`, `retain_commits`, `retain_borrowed`,
  `record_merged`, `drop_retained` keep their current signatures; their
  internals change per points 2–3, and `drop_retained` on partial failure
  now returns `Err` describing which refs it couldn't remove, rather than
  silently reporting `Ok(())`.
- `read_worktree`/`remove_read_view`/`prune_read_views` keep their
  signatures; their retention semantics change per point 4.

## Testing

- Every reproduction the two reviews used becomes a regression test:
  shallow-source contamination, concurrent `ensure_branch` racing on
  `FETCH_HEAD`, the nested-namespace/ledger collision, partial-failure
  namespace drop (a locked ref blocking one delete in a transaction),
  `reachable` on a probe failure vs. a genuine miss, and a read-view
  surviving its retaining ref being dropped elsewhere.
- The namespace-encoding scheme gets direct unit tests for injectivity
  (component-with-embedded-comma vs. two components) and for the
  attack case (a namespace component crafted to equal another write's raw
  sha), matching the scratch-repo verification done during design.
- Concurrency tests exercise the compare-and-swap paths directly: two
  concurrent `ensure_branch` calls for different branches, two concurrent
  `retain_borrowed` calls into overlapping namespaces.

## Non-goals / follow-ups

- **F6** (crash-reclamation sweep for abandoned namespaces) and **F7**
  (quiescence check for safe GC) remain real gaps, unaffected by this
  rework — they're about operational lifecycle, not the correctness bugs
  fixed here. Still tracked as curia follow-ups.
- **F9** (namespace isolation isn't a security boundary) is an accepted
  trust-model property this rework doesn't change; the comma-marker
  scheme is a collision-safety mechanism, not an access-control one — any
  caller can still choose any namespace.
- curia's project-scope-retention work (separate branch) can build its
  project/job grouping directly on the recursive namespace scheme in
  point 1 without needing clone-pool API changes.

## Source pointers

- `2026-06-28-write-through-and-read-view.md` — the settled architecture
  this doc keeps.
- `curia/docs/design/2026-07-16-write-through-read-view-review.md` —
  external review, architecture endorsed.
- Tracker issue LOCAL-17 — both review transcripts (Claude `/code-review`
  and Codex `gpt-6-astra`) in full, with line-level findings.
- `curia/docs/project-scope-retention-handoff.md` — F1/F6/F7/F9 and the
  downstream project this rework's namespace design keeps compatible
  with.
