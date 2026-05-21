# clone-pool — review findings & execution plan

Date: 2026-05-14
Status: in-progress

Outcome of the codebase review conducted on 2026-05-14. Each item below
is sized to a single commit. Phases group related work; commits within
a phase ship one at a time, each with its own review pass before merging
to `main`.

Status legend: `[ ]` todo · `[~]` in progress · `[x]` done · `[?]` needs decision

---

## Audit note (2026-05-14, post-review)

After the initial review, an audit of unmerged remote branches turned up
two long-lived feature branches with substantive work, plus two
already-superseded branches:

- `origin/anchor-check` (8e9e216, April 24) — implements pool-anchor /
  misrouted-release defense. **Directly addresses original review
  finding #4** ("release doesn't validate clone matches pool"); the
  finding was wrong to say the logic was absent. Rebased + merged as
  C0 below.
- `origin/persistence-v1` (b8999cf, April 18) — JSON-tracked
  allocations with `reclaim_orphans` for crash recovery (15 tests).
  **Obsoletes the originally-proposed C7** (quarantine half-prepared
  dests). Rebased + merged as C-persist below.
- `origin/chore-158-branch-check`, `origin/feat-192-clone-pool-cleanup` —
  both fully superseded by content already on `main`. Local-tracking
  refs deleted.

---

## Phase 0 — Reviving unmerged feature branches

### [x] C0. Rebase `origin/anchor-check` onto main — `ed1e0c2`

Pool-anchor / misrouted-release defense. `<name>-clones/.anchor`
records the template HEAD on first allocate; `release` rejects clones
that don't contain the anchor. Adds public `read_pool_anchor` /
`write_pool_anchor`.

**Outcome.** Rebased 8e9e216 onto current `main`. Single conflict at
the end of the test module (both sides appended tests) — resolved by
keeping both blocks. 168 lines + 4 tests. All 41 tests pass.
Reviewer flagged a tiny TOCTOU in `release` (anchor read outside
lock) — captured as follow-up. No peer callers of the new API.

### [x] C0-followup. Anchor check TOCTOU + API encapsulation

Reordered `release` to take the pool lock first, then run the anchor
check, dirty-tree check, sanitize, rename, and record-drop — all
under one lock acquisition. Previous order did `has_uncommitted` +
`reset --hard` + `clean -fdx` *outside* the lock, then acquired the
lock just for the rename, with the anchor read also outside. TOCTOU
window: brand-new pool's anchor could be written by a concurrent
`allocate` between `release`'s anchor read and lock acquisition,
admitting a misrouted clone.

Also dropped `pub` from `read_pool_anchor` / `write_pool_anchor`.
Their correctness depends on holding the pool lock; encoding that
as a doc comment for external callers is fragile. The only callers
in this repo and the peer projects (skookum, council-skookum) are
`allocate` (which holds the lock) and in-crate tests.

Softened the misrouted-clone error wording from "clone has unrelated
history" to "anchor commit absent from clone's object database" —
`has_commit` checks object presence via `git cat-file -e`, not graph
reachability, so "unrelated history" was technically misleading.

**Outcome.** ~40 lines of changes. New regression test
`release_rejects_misrouted_clone_without_mutating_it` pins that an
untracked file in a misrouted clone survives rejection (proving no
`git clean -fdx` runs before the anchor check). All 60 tests pass.
Concurrent-release coverage already exists at
`concurrent_releases_produce_distinct_slots` and still passes under
the new ordering.

### [x] C-persist. Rebase `origin/persistence-v1` onto main — `f38904c`

Allocation tracking + `reclaim_orphans`. Per-allocation JSON records
under `<name>-allocated/<slot_id>.json` written under the pool lock;
`reclaim_orphans` walks records whose PID is dead (via
`/proc/<pid>`) and force-recycles their stranded clones. Adds
`serde` + `serde_json`.

**Outcome.** Rebased b8999cf onto post-C0 `main`. Five conflicts:
one in `allocate` (restructured the three-arm cascade to fall
through to a trailing `write_allocation_record`), four interleaved
in the test module (resolved by reverting conflicts to ours-side,
then appending persist-v1's pure additions verbatim before the
module's closing brace). 656 insertions / 37 deletions, 15 new
tests. All 56 tests pass. Reviewer flagged two non-blocking nits
(`reclaim_orphans` count semantics for phantom-record purges;
half-prepared dest leak window between `clone_local` and
`write_allocation_record`) — captured as follow-up. No peer callers.

### [x] C-layout. Per-repo umbrella dir layout — `b893a5b`

Replace the prefix-based pool layout (`<name>/`, `<name>-clones/`,
`<name>-allocated/`) with a per-repo umbrella `<pool>/<name>/`
containing fixed-named subdirs (`template/`, `clones/`, `allocated/`,
`retained.git/`) and files (`anchor`, `lock`). Pool-level names
carry no semantics — any identifier works.

**Outcome.** API break: every public function that took
`pool_clones_dir` / `pool_template` / `(pool_dir, name)` now takes
`repo_dir`. 601 insertions / 505 deletions. 54 library tests + 3
integration tests pass. Two `allocated_dir_*` tests removed (the
suffix-strip logic they covered is gone). README + new
`docs/2026-05-15-umbrella-layout.md` document the new layout and
migration. **Subsumes original C3 (clean --all template-wipe) and
C4 (lock relocation).** Peer projects (skookum, council-skookum)
still consume the old API and need follow-up commits.

### [x] Follow-up: Restore slot on `prepare_clone` failure

In `allocate`'s slot path, if `prepare_clone` fails after the slot has
been renamed into `dest`, the wrapper does `remove_dir_all(dest)` —
permanently losing a previously-valid recycled slot. Pre-existing
behavior since before C-persist; flagged during C-persist-followup
review. Fix: rename `dest` back into `clones/` (under the same lock)
when `prepare_clone` errors, so transient fetch failures don't shrink
the pool by one slot.

**Risk.** Low. Adds a single rename on the error path.

**Outcome.** `materialize_allocation` now distinguishes the slot path
from the fresh-clone / retain-repo paths internally. On slot-path
`prepare_clone` failure, the half-prepared `dest` is renamed back into
`clones/` at `next_slot_index` (under the still-held pool lock) before
the error propagates; the wrapper's `remove_dir_all(dest)` then runs
on a path that's already been moved away, so it's a no-op. If the
restore rename itself fails (rare — same-filesystem rename on a path
that just successfully rename'd the other direction), the original
error is annotated with the rename failure and `remove_dir_all` falls
through to avoid leaking a half-prepared dest. Fresh-clone and
retain-repo failures still warrant `remove_dir_all` since their
partial state is unrecoverable.

New regression test `allocate_preserves_slot_when_prepare_clone_fails`
pins the invariant: pre-populate a slot, allocate against a bogus SHA
(forces `reset_to` failure inside `prepare_clone`), verify the slot
count is preserved and the restored slot is reusable for a subsequent
successful allocate.

### [x] API-opaque. Hide implementation details behind opaque handles

Replace the path-based free-function public API with three opaque
handle types: `Pool`, `RepoPool`, `AllocatedClone`. Every old free
function (`allocate`, `release`, `is_clean`, `has_commit`,
`resolve_commit`, `reset_to`, `clone_local`, `shallow_clone`,
`ensure_branch`, `ensure_pool_branch`, `clean_clones`,
`retain_commits`, `drop_retained_refs`, `discard_changes`,
`has_uncommitted_changes`, `is_process_alive`, `reclaim_orphans`)
becomes a crate-private helper or a method on the new types. Path
generators (`repo_dir`, `template_dir`, `clones_dir`, `allocated_dir`)
and the `AllocationRecord` struct + schema const lose `pub`. Drop
`validate_clones` / `setup_session` / `remove_clones` orchestrators
entirely — they were 2-3 line caller loops.

New public surface:

- `Pool::{open, root, repo, repos, clean_all}`
- `RepoPool::{root, name, is_initialized, init, ensure_branch,
  resolve, allocate, adopt, retain_commits, drop_retained,
  reclaim_orphans, clean, recycled_slot_count}`
- `AllocatedClone::{path, head, resolve, is_clean,
  has_uncommitted_changes, has_commit, reset_to, discard_changes,
  fetch_from_template, release}`

`adopt(path)` reconstructs a handle from a path — the CLI's release /
discard / validate paths use this, and peer code that persists clone
paths across process boundaries will too.

**Outcome.** 600+ insertions / 360+ deletions across `src/lib.rs`,
`src/main.rs`, `tests/local_only_repo.rs`, `README.md`. All 59 tests
pass (4 new). Pre-existing `reclaim_orphans` lock-ordering bug
(early-return outside lock) fixed in the same commit. Peer projects
(skookum, council-skookum) still consume the old free-function API
and need follow-up commits.

### [x] Follow-up: `AllocatedClone::reuse_at(commit)`

`release()` consumes `self`, so the "release + immediately re-allocate
at a new commit" pattern requires `clone.release()?; repo.allocate(path, sha)?`,
which takes the pool lock twice and round-trips through slot rename.
For high-churn callers (build sandboxes, the PR-job loop re-acquiring
at an advanced base after a Rebase decision) this is wasteful.

**Outcome.** Added `AllocatedClone::reuse_at(commit)`: one pool-lock
acquisition through anchor-check → fetch-if-absent (template, then
retain repo for post-yield WIP commits, mirroring
`materialize_allocation`) → `reset_to` → strip `refs/retained/**`. No
directory rename, and — critically for the slot-lifecycle invariants —
the allocation record is left untouched, so the clone stays
continuously owned and `reclaim_orphans` never sees an inconsistent
state. Destructive by design (discards uncommitted work + unreachable
commits); callers preserve WIP via `retain_commits` first, exactly as
before `release`.

`reset_to` stays the lightweight, lock-free, no-fetch primitive (it
assumes the commit is already present); `reuse_at` is the heavier
"recycle this clone for a new job" operation.

Verified: 92 lib + 3 integration + 1 doctest pass; clippy clean. New
tests: `reuse_at_fetches_and_resets_to_new_template_commit`,
`reuse_at_recovers_retained_wip_commit`,
`reuse_at_discards_uncommitted_changes`,
`reuse_at_preserves_allocation_record`.

### [x] Follow-up: Use git porcelain mode throughout clone-pool

`push_retained_to_upstream` previously classified push outcomes
(LeaseStale, NotFastForward, etc.) by substring-matching `git push`'s
human-facing stderr — fragile across git versions. `git push
--porcelain` emits one line per ref prefixed `!` (rejected) `+`
(forced) `*` (new) `-` (deleted) with a structured reason code
(`stale info`, `non-fast-forward`, `fetch first`, ...). Switching to
porcelain is more robust and cleaner.

Apply the same principle to every git command in clone-pool where
output parsing is fragile (e.g. status, fetch). Goal: eliminate
substring matching on human-facing output.

**Outcome.** `push_retained_to_upstream` now invokes
`git push --porcelain` and classifies the rejected-ref line by
`<flag>` (`!` rejected) and the `(<reason>)` field — `stale info` →
`LeaseStale`, `non-fast-forward`/`fetch first` → `NotFastForward`,
anything else → `OtherGitError`. The lost-response idempotency
fallback (ls-remote re-check) is preserved.

**Audit findings.** Every other git invocation in `src/lib.rs` was
inspected. The remaining sites are already structured:
`is_clean` / `has_uncommitted_changes` use `git status --porcelain`,
`drop_retained_refs` uses `git for-each-ref --format=%(refname)`,
`ls_remote_branch` parses tab-separated `ls-remote` output,
`resolve_commit` parses raw `rev-parse` SHA output, and
`has_commit` / `is_ancestor_in` rely on exit codes only.
`clone_local` / `shallow_clone` / `retain_commits`'s inner `git
push` only embed stderr in error messages without classifying it.
No further conversions were required.

---

## Phase 1 — Safe, scoped fixes

### [x] C1. Remove dead public API — `cdefb74`

`is_moving_ref` (src/lib.rs:149) was `pub` and unit-tested but no longer
called by `resolve_commit` since the local-first refactor (#142).
`SKIP_FETCH_ENV` (src/lib.rs:135) was `#[deprecated]` and unread.

**Action.** Deleted both items, their tests, and a trailing comment
referencing them.

**Outcome.** 73-line deletion in src/lib.rs. No callers in this crate
or peer projects `skookum`/`council-skookum`. Stale doc comments in
council-skookum referencing `CLONE_POOL_SKIP_FETCH` to be cleaned up
in that repo separately.

### [~~x~~] ~~C2. Simplify `reset_to`~~

**Dropped on closer inspection.** The plan claimed
`checkout --detach <c>` and `reset --hard <c>` were redundant. They
are not: `checkout --detach` puts HEAD in detached mode before the
move, which is the load-bearing step. Without it, a bare
`reset --hard <c>` rewrites whichever branch HEAD is currently on
(e.g. `main`) to `<c>`, silently mutating branch metadata that the
next slot user will inherit. The two ops cooperate, they don't
duplicate. `reset --hard` after `checkout --detach` is technically
redundant in the happy path but cheap defensive coverage if the slot
arrives non-clean for any reason.

### [~~x~~] ~~C3. Fix `clean --all` template-wipe bug~~

**Subsumed by C-layout (`b893a5b`).** The bug existed because pool
state used a prefix-naming convention (`<name>` for template,
`<name>-clones/` for slots). The new umbrella layout puts everything
under `<pool>/<name>/` with no prefix semantics — `<name>` can be any
identifier and there's no collision to defend against. `cmd_clean`
now iterates pool subdirs and acts only on ones with a `template/`
child.

---

## Phase 2 — Lock handling

### [~~x~~] ~~C4. Move lock file out of clones dir~~

**Subsumed by C-layout (`b893a5b`).** The lock now lives at
`<repo_dir>/lock` (alongside `template/`, `clones/`, etc.), outside
the slot dir that `clean_clones` removes. The race where
`clean_clones` wiped its own lock file is gone.

### [x] C5. Shorten lock holding time in `allocate`

`allocate` previously held the exclusive flock for the slot scan,
the rename, *and* the post-rename `prepare_clone` (fetch + reset +
clean) or full fresh clone. Only scan-and-rename needs the lock; the
rest runs on a path no longer in the pool.

**Outcome.** `allocate` now splits into two phases:

1. **Claim** (lock held): anchor read/write (first allocate only),
   allocation-record write, slot scan + rename — *or* the decision
   to fall through to a fresh clone. Returns an `AllocationClaim`
   enum describing which finishing path to take.
2. **Finishing** (lock dropped): `prepare_clone`'s fetch / reset /
   clean for a recycled slot, or `clone_local` + retain-fetch +
   reset for a fresh clone. `dest` is owned exclusively by this
   process via the pre-written allocation record, so no further
   serialization is needed.

The cleanup-on-error path (`remove_dir_all(dest)` +
`remove_allocation_record`) runs without the lock; it's safe because
the record is keyed by `slot_id_for(dest)` and `dest` is solely owned
by this process. `reclaim_orphans` walks records atomically under the
same lock, and it decides per-record by PID liveness, which is
unaffected by our lock-free finishing.

Concurrency test `allocate_drops_lock_before_prepare_clone_phase`
demonstrates the change: under 4 concurrent allocates with the old
behavior, an outside LOCK_NB probe succeeds on <1% of attempts; with
the new lock scope, the probe succeeds on >80% (most of the wall
time the lock is free for any of the four allocates' finishing
phases). The test asserts a >25% success rate so it stays robust on
loaded machines.

**Risk.** Medium — concurrency tests must keep passing, including
the no-slots fallback path. **Note:** `allocate` writes both the
pool anchor (on first call) and a per-allocation JSON record while
holding the lock. Any restructure has to preserve both writes under
the lock, since `reclaim_orphans`'s lock acquisition is what
serializes against it.

---

## Phase 3 — Retain-repo correctness

### [x] C6. Stop leaking retained refs into recycled slots

`allocate`'s retain-repo path in `materialize_allocation` previously
fetched `+refs/retained/*:refs/retained/*` into `dest`. After the user
released that clone, those refs ended up in the recycled slot and
survived into future allocations of unrelated jobs. The wildcard also
pulled every namespace, not just the one the caller needed.

**Action taken.** Two-part:

1. Replaced the wildcard refspec with a SHA-direct fetch
   (`git fetch --no-tags <retain> <base_commit>`). Objects land
   under FETCH_HEAD; `reset_to` pins them as HEAD-reachable. No
   `refs/retained/**` ref is created in the clone. Local bare repos
   permit SHA-direct fetches without `uploadpack.allowAnySHA1InWant`.
2. Added `strip_retained_refs` helper. `release` calls it after the
   anchor/dirty checks and the `reset --hard HEAD` + `clean -fdx`
   sanitize pass, before the slot rename — all under the existing
   pool lock — so any `refs/retained/**` refs a clone accumulated
   (legacy state, or any future code that writes such refs) are
   dropped before the slot is recycled.

**Tests.** `allocate_uses_retained_git_for_wip_sha` still passes.
Two new regressions added:

- `allocate_via_retain_does_not_pull_refs_retained_into_clone` —
  retains two SHAs under separate namespaces, allocates only one,
  asserts the destination clone has zero `refs/retained/**` refs
  (and specifically that the unrequested namespace's ref didn't
  leak).
- `release_strips_retained_refs_before_recycling_slot` — plants a
  stale `refs/retained/leftover/abc` ref in a clone, releases it,
  asserts the recycled slot has zero `refs/retained/**` refs.

### [~~x~~] ~~C7. Restore (or quarantine) failed-allocate slots~~

**Dropped.** Subsumed by C-persist (`reclaim_orphans` from
persistence-v1), which walks crashed PIDs and reclaims their stranded
clones at startup rather than only on the cleanup-from-failure path.
A separate quarantine pass would be redundant.

---

## Phase 4 — Documentation

### [x] C8. README updates

The README was silent on three things callers should know about:

1. `retain_commits` / `drop_retained_refs` — substantive library
   surface, no mention.
2. Unbounded slot growth — pool grows on every release; `clean` is
   the only cap.
3. `resolve_commit` returns local SHAs — the library example uses
   `ensure_pool_branch` which can return stale, and a reader would
   reasonably expect the upstream tip.

**Outcome.** Item 1 was already covered by the opaque-API README
rewrite (`Other surface highlights` section documents both
`retain_commits` and `drop_retained`, plus the `push_retained_to_upstream`
primitives added in C-merge). Items 2 and 3 added as a new "Caveats"
section: unbounded slot growth + `clean`-as-cap; `resolve`'s local-view
staleness contract + when to use `ensure_branch`. Caveats also points
operators at the retained-objects design doc for the GC story.

### [x] C9. Design-doc follow-up

`docs/2026-04-14-clone-pool-design.md` claims verbatim extraction
from a kbtz commit but the `.retained.git` machinery landed later.

**Outcome.** Added `docs/2026-05-17-retained-objects.md` — companion
design doc covering motivation (AskManager yield), umbrella layout
(`<repo_dir>/retained.git/`), ref-namespacing (`refs/retained/<ns>/<sha>`),
the full lifecycle (`retain_commits`, allocate's retain hit path,
`drop_retained`, `push_retained_to_upstream`), concurrency
(per-ref git locks, FETCH_HEAD-in-retain-repo caveat), the
unbounded-growth gap, anchor non-interaction, and the
bare-repo-vs-template / ref-vs-tag / per-namespace-vs-TTL tradeoffs.
The retained-ref leakage into recycled slots is referenced as
C6 rather than re-described.

**Design gap flagged.** No `RepoPool::gc_retained()` exists; retain GC
is a manual operator task with no advisory locking against in-flight
retains. Worth a separate follow-up.

---

## Phase 6 — v0.2 hardening

Surface gaps that real callers (build sandboxes, agent runners) have
hit since v0.1. Each item is additive on the `AllocatedClone` handle
and preserves back-compat. (Numbered Phase 6 because Phases 3–5 are
already taken; "v0.2 hardening" is the load-bearing label.)

### [x] V0.2-1. `AllocatedClone::fetch(remote, refspec)`

`fetch_from_template` is the only built-in fetch path and pulls only
from the originating pool's template. Real consumers (e.g. a build
sandbox manager fetching a PR head ref from a fork) need to fetch
from arbitrary remotes; the workaround was shelling out to `git`
via `clone.path()`, which defeats the opaque-handle abstraction.

**Outcome.** Added `AllocatedClone::fetch(remote: &str, refspec:
&str) -> io::Result<()>` that runs `git -C <clone> fetch <remote>
<refspec>`. `remote` is whatever the caller wants to pass to `git
fetch` (URL, local path, or named remote already configured in the
clone); the method does not add or remove remotes. Tests cover the
happy path (fetching a divergent commit from an external URL,
verifying the template is untouched) and the missing-refspec error.

### [x] V0.2-2. `AllocatedClone::status() -> io::Result<Status>`

`is_clean` and `has_uncommitted_changes` are fine as predicates but
discard the per-file detail consumers need when logging *what*
changed. The previous workaround was a manual `git status
--porcelain` shell-out from `clone.path()`.

**Outcome.** Added a `Status` struct with `modified`, `untracked`,
`staged`, and `deleted` `Vec<PathBuf>` buckets, derived from `git
status --porcelain` v1. A file lands in more than one bucket when
both columns of porcelain carry status — e.g. `MM` shows in both
`staged` and `modified`, and `D ` / `AD` show in both `staged` and
`deleted`. Renames record only the destination path. The struct is
`Debug + Clone + PartialEq + Eq` and intentionally *not*
`Serialize`, so the bucketing can evolve without becoming a wire
format. Tests cover clean / modified / untracked / staged / deleted
/ mixed paths plus a synthetic-input test for the dual-column
parser edges.

---

## Phase 5 — Decision-required (deferred)

These items need a design call from the user before implementation.

### [?] D1. `resolve_commit` freshness semantics

`ensure_pool_branch` only fetches when the branch is *missing*
locally. Subsequent calls return stale SHAs even though origin may
have advanced. Options:

- **A.** Rename to `ensure_branch_present` and add a separate
  `refresh_pool_branch` that always fetches.
- **B.** Change behavior: always fetch in `ensure_pool_branch`. One
  extra network round-trip per call.
- **C.** Add a `refresh: bool` parameter, default false (back-compat).

### [?] D2. `is_clean` vs `has_uncommitted_changes`

Two functions with nearly-identical names disagree on untracked
files. Options: rename for clarity (`is_pristine` vs
`has_tracked_changes`), or fold into one with a flag.

### [?] D3. Pool size cap / LRU eviction

`next_slot_index` grows monotonically. Options: max-slots config,
LRU eviction on release, none (keep current behavior + document).

### [x] D4. Typed errors — scoped

The original sketch proposed a rich enum (`NoSuchTemplate`,
`NetworkFailed`, `DirtyWorkTree`, ...). Auditing the only real
consumer (council-skookum) showed it converts every clone-pool error
straight to `anyhow` and never matches on kind — *except* on one axis
it reasons about by hand: **terminal vs. retryable**. Two sites do
this today via workarounds:

- The acquire/park loop pre-probes with a separate `resolve` call to
  decide "bad ref (fail fast)" vs. "out of disk (park and retry)".
- The PR-job outcome collapses every `acquire_clone` failure into one
  "permanent infrastructure failure" message, even when the cause is
  transient.

A sprawling enum would have been mostly dead variants. So D4 shipped
**scoped** to the distinction that earns its keep:

```
pub enum CloneError {        // #[non_exhaustive]
    UnresolvableRef { refspec, details },  // the one terminal case
    Other(io::Error),                      // catch-all
}
impl CloneError { pub fn is_retryable(&self) -> bool { ... } }
```

`UnresolvableRef` is the only condition clone-pool can prove is
terminal (a ref that doesn't resolve never will until corrected);
everything else is `Other` and reported as "retry not ruled out".
`#[non_exhaustive]` leaves room to split out more terminal variants
(e.g. a reliably-detected `NetworkFailed`) when a consumer needs them.

**Interop / migration cost.** `CloneError: std::error::Error`, with
`From<io::Error>` (internal `?` unchanged) and `From<CloneError> for
io::Error` (callers on `io::Result`, and the CLI, keep working). The
peer's `map_err(anyhow::Error::from)` and `anyhow!("{e}")` sites need
no changes. All public fallible methods now return
`Result<T, CloneError>`. New tests:
`unresolvable_ref_is_typed_and_terminal`, `other_errors_are_retryable`,
`clone_error_io_error_interop`.

### [?] D5. `fsck` / integrity command

`clone-pool fsck <pool>`: enumerate slots, verify each is a valid
git repo, report orphans and quarantine. Worth-it the first time a
CI runner OOMs mid-allocate. **Note:** persistence-v1 (C-persist)
already provides programmatic `reclaim_orphans`; D5 would expose a
CLI surface and add deeper integrity probes on top.

---

## Phase 3 — v0.2 hardening

Following the standalone API adoption-readiness review (post-C-merge),
a slate of items was queued for v0.2.

### [x] v0.2 polish. clap feature gate + top-level rustdoc example

`clap` was a runtime library dependency even though only `src/main.rs`
(the CLI) used it. Library consumers had to compile it unconditionally.
Also `cargo doc` readers landing on the crate didn't see any example —
the README had one but rustdoc didn't.

**Outcome.** `clap` is now gated behind a `cli` feature
(`default = ["cli"]` so `cargo install --path .` still works
out-of-the-box; library-only consumers use
`--no-default-features` or `default-features = false`). The
`[[bin]]` declaration sets `required-features = ["cli"]`.

A focused `# Example` block was added to the module-level rustdoc in
`src/lib.rs`, marked `no_run` (the example references network paths)
but compile-checked as a doctest so it can't silently drift from the
API.

Verified: `cargo build --no-default-features` builds the library
without clap; `cargo build` builds binary + library; doctest passes;
all 70 lib + 3 integration tests pass; clippy clean.

### [x] V0.2-3. Adoption-readiness blockers + typed handles

Bundle of small but related changes surfaced by the v0.2 adoption-
readiness review:

- **`is_process_alive` portability.** The old `/proc/<pid>` check
  is Linux-only and silently treats *any* read failure as "dead" —
  on macOS that means `reclaim_orphans` would mass-reclaim live
  allocations. Replaced with `libc::kill(pid, 0)`, the standard
  POSIX existence probe: `ESRCH` ⇒ dead, `EPERM` ⇒ alive (foreign
  uid), any other error ⇒ conservatively alive.

- **`adopt` validation.** Previously `adopt` produced a handle for
  any `path` without verifying it existed, was a directory, was a
  git repo, or had a matching allocation record in this pool.
  A typo could move arbitrary directories into recycled slots on
  release. `adopt` now returns `io::Result<AllocatedClone>` and
  rejects `NotFound` for each of those four conditions. Three new
  tests cover the rejection paths.

- **`Sha` newtype.** `String` was used for both genuine SHAs
  (return values from `resolve` / `head`, retained-commit identity,
  push CAS arguments) and arbitrary commitish input (the
  `commit: &str` passed to `reset_to` / `has_commit`). Introduced
  `pub struct Sha(String)` with `#[serde(transparent)]`, `AsRef<str>`,
  `Display`, and `From<{String, &str}>`. SHA-output positions now
  return `Sha`; commitish-input positions stay `impl AsRef<str>`
  to match git's flexibility (branches, tags, partial SHAs, etc).

- **`AllocatedClone: Serialize + Deserialize`.** Previously, any
  consumer that needed to round-trip a handle through a durable
  boundary (workflow journal, IPC, on-disk state) had to degrade to
  a raw path and reconstruct via `adopt`. With the handle itself
  serde-able, callers retain the typed wrapper across the boundary;
  `adopt` is now reserved for genuinely path-only entry points (the
  CLI `release` / `discard` / `validate` commands).

- **Lexical path normalization in `slot_id_for`.** Allocation
  record lookup is path-identity-keyed, so `/foo/bar/` and
  `/foo//bar` previously produced different slot IDs. Added a
  lexical (no-I/O, no symlink-resolving) normalizer that collapses
  `.`, repeated separators, and trailing slashes before hashing.

Verified: 84 lib + 3 integration + 1 doctest pass; clippy clean.
New tests: `sha_serde_round_trip`,
`allocated_clone_serde_round_trip`,
`adopt_rejects_paths_with_no_allocation_record`,
`adopt_rejects_nonexistent_path`,
`adopt_rejects_non_git_directory`.

### [x] V0.2-4. Retain-repo locking

`retain_commits`, `drop_retained`, and the push primitives all mutate
or read the shared bare retain repo (`retained.git`) with no
clone-pool-level coordination — they relied entirely on git's per-ref
and object-db locking. The real gap: two concurrent `retain_commits`
calls on a pool whose retain repo doesn't exist yet can interleave
`git init --bare` and leave a malformed bare layout.

**Outcome.** Added a dedicated **retain lock** (`flock` on
`<repo_dir>/retained.lock`), separate from the pool lock so retain
traffic still overlaps `allocate`'s lock-free phase and the two locks
never nest. It is held only across the *local structural* mutations —
retain-repo creation + ref pushes in `retain_commits`, ref deletes in
`drop_retained` — and **never across network I/O**. The read/network
paths (`push_retained_to_upstream`, `preflight_push_retained`'s
upstream fetch) deliberately do not take it; they're safe against
concurrent retain writes via git's object database, and ancestry uses
explicit SHAs not `FETCH_HEAD`. Generalized `PoolLock` with an
`acquire_retain` constructor; documented the contract on `allocate`,
both push methods, and the retained-objects design doc's Concurrency
section.

Verified: 88 lib + 3 integration + 1 doctest pass; clippy clean. New
test `retain_commits_is_safe_under_concurrency` races 8 threads and
`git fsck`s the result.

---

## Phase 7 — v0.3

### [x] V0.3-1. Scoped `reclaim_orphans_in(scope)`

`reclaim_orphans()` walked *every* allocation record and force-recycled
any whose owning PID was dead. PID liveness is the wrong signal for
workflow runtimes (skookum-style) where the OS process can die while
the logical workflow lives on across restarts — a periodic unscoped
sweep would clobber an in-flight workflow's clone. Nothing wired up
such a sweep yet, but the API was unsafe-by-default for that use case.

**Outcome (breaking).** Replaced `RepoPool::reclaim_orphans()` with
`RepoPool::reclaim_orphans_in(scope: &Path)`, which only processes
records whose `dest_path` is under `scope`. There is deliberately no
unscoped variant: every caller must name the dead subtree, so a sweep
can't reach clones it doesn't own. Matching is lexical — both `scope`
and each `dest_path` go through `normalize_path` (the same helper
`slot_id_for` uses), then `dest_path.starts_with(scope)`; no filesystem
I/O, consistent with v0.2's path handling. Admin "sweep a managed
subtree" passes that subtree's root; passing `/` matches everything
(the behavior this API exists to discourage).

This is a public-API break — it should land in the same release that
introduces the consumer's adoption of the scoped call.

Verified: 93 lib + 3 integration + 1 doctest pass; clippy clean. New
test `reclaim_orphans_in_skips_out_of_scope_orphans` proves a dead-PID
orphan outside the scope is left fully intact (directory + record).

---

## Execution protocol

1. One commit per checkbox above. No bundling.
2. Each commit is built in its own git worktree under
   `~/clone-pool-wt/<commit-id>/`, on a feature branch named after
   the commit ID (e.g. `c1-remove-dead-api`).
3. After implementation, a reviewer agent reads the diff and
   reports concerns. If clean, the branch is fast-forward-merged
   into `main` and the worktree is removed. If issues, fix in the
   same worktree and re-review.
4. `cargo test` and `cargo clippy -- -D warnings` must pass in the
   worktree before review starts.
5. This plan file is updated after each merge: status checkbox
   flipped, brief commit-hash note appended.
