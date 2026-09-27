# clone-pool

A small Rust library and CLI for managing a pool of reusable local git
clones. Allocating a clone is cheap: you get back either a recycled clone
(fast-forwarded to the requested commit if needed) or a fresh local clone
from the pool's mirror. Releasing a clone returns it to the pool for
reuse. This is useful when you need many short-lived working copies of
the same repo — e.g. build sandboxes, agent session directories, or
parallel CI workers.

## Install

```
cargo install --path .
```

This builds and installs the `clone-pool` binary into your Cargo bin
directory (usually `~/.cargo/bin/`).

## Development

```
cargo build
cargo test
```

`rust-toolchain.toml` pins the Rust version. `rustup` reads it
automatically, so `cargo` in this directory uses the pinned `rustc`,
`rustfmt` and `clippy` whatever your default toolchain is. Because the
repository sets no `rustfmt.toml` or `clippy.toml`, each tool's built-in
defaults are the style and lint rules, and those defaults shift between
releases — the pin is what keeps `cargo fmt --check` and `cargo clippy`
agreeing from one machine to the next.

Git hooks live in `.githooks/` and are opt-in per clone:

```
git config core.hooksPath .githooks
```

`pre-commit` then runs formatting, build and lint checks, and `pre-push`
runs the full test suite.

The tests build throwaway git repositories as fixtures, which would
otherwise inherit your own `core.hooksPath` and let a personal hook decide
whether the suite passes. `.cargo/config.toml` overrides that for every git
the tests spawn; run `cargo` from inside the repository so it applies, as
cargo finds the file by walking up from the directory you invoke it in.

## Pool layout

A pool directory holds one or more named repos. Each repo's state lives
under its own umbrella directory `<pool>/<name>/`:

```
<pool-dir>/
└── <name>/
    ├── pool.git/          # non-shallow bare mirror: origin tips,
    │                      #   refs/retained/wip/**    (in-flight WIP),
    │                      #   refs/retained/merged/** (durable ledger)
    ├── clones/            # recycled slots, numbered 0, 1, 2, ...
    ├── allocated/         # JSON record per live allocation
    ├── read-<digest>/     # detached read-view worktrees, one per (owner, branch)
    ├── anchor             # commit every released clone must contain
    ├── lock               # flock target for serializing allocate/release/clean
    └── retained.lock      # flock target for serializing retain-namespace operations
```

Two locks. `lock` serializes the clone-slot directory
moves, which git ref transactions cannot express. `retained.lock`
serializes operations on retain namespaces — `retain_commits`,
`retain_borrowed`, `drop_retained`, and a read view's lease — because
some of them read a namespace's refs and then write based on what they
read: a drop lists a namespace and deletes that list, and a read view
swaps its old lease for a new one. Git's per-ref transactions keep each
write atomic but cannot stop a ref added between the read and the write.
The merged ledger takes neither lock: its entries are named by their own
sha, written once, and never dropped. The locks nest in one place —
pruning read views takes `retained.lock` while holding `lock` — and
always in that order, so they cannot deadlock.

Allocating a clone moves a slot from `clones/` to your destination path
(or fresh-clones from the mirror if no slots are free) and checks out
the requested commit. The first allocate writes `anchor` (the mirror's
HEAD at that moment); subsequent releases verify the clone contains
that commit, so a clone misrouted to the wrong pool is rejected instead
of silently parked as a recycled slot. Releasing then puts the clone
back as a new numbered slot after verifying there are no tracked
uncommitted changes.

Pool-level names (the `<name>` directory) carry no naming convention —
any identifier works. Internal subdirectories (`pool.git/`, `clones/`,
`allocated/`, `read-<digest>/`) and files (`anchor`, `lock`,
`retained.lock`) are
fixed-named; the umbrella keeps them from colliding with sibling repos.

The mirror is non-shallow and holds full history for every commit that
reaches it — origin's branches, every retained commit, and every merge
recorded in the ledger — so an engine can inspect any of those by sha
with no advance knowledge of which and no fetch. A commit a session made
but never retained stays in that session's clone only. Selected public
surface (see rustdoc for contracts):

- `init(source_url, branch)` — build the mirror for a base branch, or for
  the source's default branch when `branch` is `None`.
- `record_merged(sha)` — write the durable `refs/retained/merged/<sha>`
  ledger entry on a merge (fetching a not-yet-present merge oid first); the
  write-through record of a merge result.
- `retain_borrowed(namespace, sha)` — anchor an already-retained sha under a
  new namespace, so a dependent job holds its own ref on a base a sibling
  produced and survives the producer's teardown drop.
- `read_worktree(branch, owner_key)` — build/refresh a detached read-view
  worktree off the mirror, anchoring the commit it checks out with its own
  retained ref; `remove_read_view` / `prune_read_views` release one (and
  its ref) and reclaim stale ones.
- `reachable(sha)` — classify a sha as durably held (a ref points directly
  at it) vs not, so a reader can tell recorded work from a permanent miss.

## Quickstart

```bash
# Initialize a mirror from an existing local repo (or any URL).
clone-pool add /tmp/mypool myrepo https://github.com/foo/bar.git --branch main
# prints the resolved HEAD SHA, e.g. 3a2b1c0...

# Allocate a clone at a specific commit.
clone-pool acquire /tmp/mypool myrepo /tmp/work --commit 3a2b1c0...

# ... do work in /tmp/work, commit as needed ...

# Return the clone to the pool.
clone-pool release /tmp/work /tmp/mypool myrepo

# See pool state.
clone-pool status /tmp/mypool
# myrepo  HEAD=3a2b1c0...  recycled_slots=1
```

## Commands

| Command | Purpose |
|---|---|
| `add <pool-dir> <name> <url> [--branch <b>]` | Create the mirror for a new repo in the pool, for `<b>` or the source's default branch. |
| `ensure <pool-dir> <name> --branch <b>` | Resolve branch `<b>` to upstream's current tip and land it in the mirror. Prints the SHA. |
| `acquire <pool-dir> <name> <dest> --commit <sha> [--session <id>]` | Allocate a clone at `<dest>`, checked out to `<sha>`. With `--session`, records durable ownership (canonicalized to an absolute path) so `sessions`/a `Stop` hook can find it later. |
| `release <clone-dir> <pool-dir> <name> [--session <id>]` | Return a clone to the pool's recycled slots. Fails on dirty tracked files. With `--session`, clears the ownership record from `acquire --session` (must match). |
| `discard <clone-dir> <pool-dir> <name>` | Hard-reset and clean to throw away in-progress work. |
| `validate <clone-dir> <pool-dir> <name> --commit <sha>` | Check the clone is clean and contains `<sha>`. Exits 1 on problems. |
| `status <pool-dir>` | Show each mirror's HEAD and recycled slot count. |
| `clean <pool-dir> [<name>]` | Remove recycled slots for one repo or all repos. Mirrors are kept. |
| `sessions <session-id> [--json]` | List clones a session still owns (acquired but not released). Empty output means nothing outstanding. |

Exit codes: `0` success, `1` operation failure, `2` bad arguments.

## Library use

The library exposes three opaque handle types — `Pool`, `RepoPool`, and
`AllocatedClone` — and no direct path manipulation. Construction is
cheap (no I/O); on-disk state appears lazily as you call methods.

```rust
use clone_pool::Pool;
use std::path::Path;

let pool = Pool::open("/tmp/mypool");
let repo = pool.repo("myrepo");

// Initialize the pool (idempotent).
let sha = repo.init("https://github.com/foo/bar.git", Some("main"))?;

// Allocate a clone at a destination path.
let clone = repo.allocate(Path::new("/tmp/work"), &sha)?;

// Use the clone:
assert!(clone.is_clean()?);
let head = clone.head()?;
// ... edit files, commit, etc. via the path() ...
let _ = clone.path();

// Return it to the pool.
clone.release()?;
```

Other surface highlights:

- `Pool::repos()` enumerates initialized repos; `Pool::clean_all()`
  wipes every repo's recycled slots.
- `RepoPool::open(repo_dir)` directly opens a repo pool by its umbrella
  directory — equivalent to `Pool::open(parent).repo(name)` but
  shorter when the caller already has the umbrella path.
- `RepoPool::resolve(refspec)`, `RepoPool::ensure_branch(branch)`,
  `RepoPool::reclaim_orphans_in(scope)`, `RepoPool::clean()`.
- `RepoPool::reclaim_orphans_in(scope)` recycles clones whose owning
  PID is dead **and** whose destination is under `scope`. There is no
  unscoped "reclaim everything" — PID liveness is unsafe as a global
  signal for workflow runtimes where the OS process can die while the
  logical run lives on, so every caller must name the dead subtree.
  `scope` is matched lexically (`dest_path.starts_with(scope)`).
- `RepoPool::retain_commits(clone, namespace, &shas)` /
  `RepoPool::drop_retained(namespace)` — preserve in-progress commits
  across `release`. `retain_commits` requires an `AllocatedClone`
  handle (the source of the objects); the retained refs live in the
  mirror under the encoded namespace (see *Retained refs accumulate* below).
- `RepoPool::preflight_push_retained(sha, target_branch)` /
  `RepoPool::push_retained_to_upstream(sha, target_branch, expected_target_at)`
  — GitHub-style pre-merge check + atomic apply. Preflight snapshots
  upstream's current branch tip and checks fast-forward eligibility;
  push does a `--force-with-lease` compare-and-swap from the retain
  repo to the mirror's `origin`. No clone allocated and no mirror
  mutation. Concurrent mergers see `Pushed` (winner), `AlreadyAtTip`
  (same SHA), `LeaseStale` (retry after re-preflight), or
  `NotFastForward` (terminal — must rebase).
- `RepoPool::push_retained_branch_to_remote(sha, remote_url, target_branch)`
  — companion to `push_retained_to_upstream` for *creating* a per-PR-
  head ref on an arbitrary remote (e.g. a fork, for a PR-publication
  backend). No lease, no force, no `ls-remote` precondition — the
  target ref is expected *not* to exist. Returns `Pushed` (created or
  fast-forwarded), `AlreadyAtTarget` (idempotent retry, remote already
  at `sha`), `RefAlreadyExists { current_sha }` (concurrent caller got
  there first; the value lets the caller recognize the lost race), or
  `OtherGitError` (transport, auth, server-side rejection that isn't
  non-fast-forward). Use this when the destination ref is per-PR and
  may not exist yet; use `push_retained_to_upstream` for the FF-onto-
  existing-default-branch merge workflow.
- `RepoPool::adopt(path)` reconstructs an `AllocatedClone` handle from
  a path — useful when the original handle was lost across a process
  boundary (e.g. you persisted the path to a database).
- `AllocatedClone` methods: `path`, `head`, `resolve`, `is_clean`,
  `has_uncommitted_changes`, `has_commit`, `reset_to`,
  `reuse_at(commit)`, `discard_changes`, `fetch_from_template`,
  `fetch(remote, refspec)`, `status`, `release`.
- `AllocatedClone::reuse_at(commit)` — re-base a live clone onto
  `commit` in place (fetching it if absent) so the same handle can be
  recycled for a new job without a `release` + `allocate` round-trip.
  Destructive like `reset_to`; takes the pool lock once and never
  renames the directory. `reset_to` stays the lightweight, lock-free,
  no-fetch primitive that assumes the commit is already present.
- `AllocatedClone::fetch(remote, refspec)` — run `git -C <clone>
  fetch <remote> <refspec>` against an arbitrary remote (URL, local
  path, or named remote already configured in the clone). Pairs with
  `fetch_from_template` when callers need to pull from somewhere
  other than the mirror — e.g. a build sandbox fetching a PR head
  ref from a fork. The method does not add/remove remotes; named-
  remote management is the caller's responsibility.
- `AllocatedClone::status() -> Status` — structured snapshot of `git
  status --porcelain` with `modified`, `untracked`, `staged`, and
  `deleted` buckets. Use when `is_clean` / `has_uncommitted_changes`
  isn't enough and the caller wants to log or branch on *which*
  files changed. A file can appear in more than one bucket when
  both columns of porcelain carry status (e.g. `MM` lands in both
  `staged` and `modified`).

Dropping an `AllocatedClone` without calling `release` leaves the
allocation record on disk; a later `RepoPool::reclaim_orphans_in(scope)`
covering its destination will sanitize the clone and recycle it.
Auto-release on Drop is intentionally not used because release can fail
(anchor mismatch, dirty tracked files) and callers should not ignore
those errors.

## Session ownership & the agent plugin

`acquire --session <id>` / `release --session <id>` record and clear a
durable ownership entry (one JSON file per owner id under
`$CLONE_POOL_STATE_DIR`, default `~/.clone-pool/sessions`), so a later
process can ask `clone-pool sessions <id>` what that owner still holds.
This is unrelated to `RepoPool::reclaim_orphans_in`'s process-PID-based
crash recovery — an owner id doesn't correspond to one OS process. A
record outlives an agent that is killed before releasing; list it with
`clone-pool sessions <id>`, then `release` the clone, or delete its
directory and the record is pruned on the next read.

`plugin/` bundles this into an agent plugin for Claude Code and Codex: a
skill teaching the acquire/commit/release workflow, plus hooks that give
every agent (and every subagent) its own owner id and block each one from
finishing while it still owns an unreleased clone. See
[`plugin/README.md`](plugin/README.md) for how it works and how to install
it.

## Caveats

**Recycled slots aren't auto-evicted.** Slot names (`clones/0`,
`clones/1`, ...) grow monotonically as identifiers, but the *count* of
slots present is bounded by the high-water-mark of concurrent
allocations: a slot only exists in `clones/` while no caller holds it,
and the next allocate consumes it. In steady-state with constant load,
the slot count converges to your concurrent-user count.

What this *does* mean: if your load drops permanently (a build cluster
scaled down, a project paused), the old slots stay until something
removes them. `RepoPool::clean()` is the only built-in eviction. Call
it after load drops, on a schedule, or at operator request.

**`RepoPool::resolve(refspec)` returns the pool's local view, which
may be stale.** Resolution tries `git rev-parse` against the mirror's
local refs first; it only falls back to a fetch when the ref name isn't
known locally. A branch name resolves to the mirror's label for it, set
when the branch first landed and never advanced, so it can trail
upstream's current tip indefinitely. When you need the current tip, use
the SHA `RepoPool::ensure_branch(branch)` returns: it always asks origin
and lands that commit in the mirror. For commit SHAs the staleness
question doesn't apply — a SHA names one commit whatever any branch has
since done. A SHA the pool has not seen, **including an abbreviated
one**, resolves by fetching the
history behind origin's branches and tags into the mirror and matching
against that, so any commit origin publishes resolves whether or not it
sits at a branch tip. A refspec that resolves nowhere is reported as the
terminal `CloneError::UnresolvableRef`, whose message names what was
tried and what to supply instead; when origin could not be asked, the
error is retryable instead, since nothing established the absence.

A short hex string is a branch or tag first and a sha prefix second, as
in git itself, so `allocate` asks origin about an abbreviated sha before
serving it from the pool — allocating one needs origin reachable, even
for a commit that lives only in the pool. A full sha needs no such
check.

**Retained refs accumulate.** `RepoPool::retain_commits` writes refs
under `refs/retained/wip/` in the mirror, encoded from the caller's
`namespace` so a namespace can never collide with the durable
`refs/retained/merged/` ledger; the objects stay until git GC. Use
`RepoPool::drop_retained(namespace)` at job teardown (an atomic,
all-or-nothing delete) and run `git -C <repo_dir>/pool.git gc
--prune=now` periodically if the mirror grows large. See
[`docs/2026-05-17-retained-objects.md`](docs/2026-05-17-retained-objects.md)
for the full lifecycle.

Run that `gc` only while the pool is quiescent — no clone-pool call of
any kind in flight against it. Several operations land objects in the
mirror before a ref anchors them (retaining, recording a merge,
resolving an unseen sha, opening a read view, allocating), and a
`--prune=now` that runs between those two steps can delete an object a
ref is about to name. clone-pool does not coordinate with an external
`gc`, so quiescence is the caller's to establish. Because recycled slots
hardlink objects out of the
mirror, a `gc --prune=now` reclaims only what no live slot still
references — expect it to free less than the mirror's on-disk growth
would suggest while slots are in use.

`RepoPool::read_worktree` writes into that same `refs/retained/wip/`
namespace too, under a `readview/<digest>` prefix scoped to one
`(owner_key, branch)` view, to keep its own checkout alive — an open
read view an operator forgets about pins objects the same way a forgotten
`retain_commits` namespace does. The `readview` namespace is reserved for
these leases: `retain_commits`, `retain_borrowed`, `drop_retained` and
`retain_reachable_in_namespace` refuse any namespace inside it, so only
`RepoPool::remove_read_view` and `RepoPool::prune_read_views` reclaim
them.

See `src/lib.rs` for the full API and tests.

## License

Apache 2.0.
