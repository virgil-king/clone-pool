# clone-pool

A small Rust library and CLI for managing a pool of reusable local git
clones. Allocating a clone is cheap: you get back either a recycled clone
(reset to the requested commit if needed) or a fresh local clone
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

Hooks are a local convenience. The gate is CI: `.github/workflows/ci.yml`
runs formatting, Clippy and the full test suite on every push, and `main`
only accepts commits whose `check` job has passed.

The tests build throwaway git repositories as fixtures, which would
otherwise inherit your own `core.hooksPath` and let a personal hook decide
whether the suite passes. `.cargo/config.toml` overrides that for every git
the tests spawn; run `cargo` from inside the repository so it applies, as
cargo finds the file by walking up from the directory you invoke it in.

## How it works

Each repository in a pool gets an umbrella directory, `<pool>/<name>/`.
It holds one non-shallow bare **mirror** (`pool.git/`), the pool's shared
object store, plus a stack of **recycled clones** and the records
that track live ones. Allocating a clone takes a recycled one and moves it
to the requested commit, or makes a fresh local clone of the mirror whose
objects are hard links to the mirror's. Releasing it cleans it and puts
it back for the next caller. Commits made in a clone can be **retained**
in the mirror before release, and merge results recorded in a durable
**ledger**, so they can be read later by sha.

[`docs/design.md`](docs/design.md) covers the layout, how objects enter
the mirror, retention and the ledger, bound upstreams, locking, garbage
collection and errors.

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
| `release <clone-dir> <pool-dir> <name> [--session <id>]` | Return a clone to the pool's recycled slots. Fails on dirty tracked files, and on a clone whose `acquire` was killed before it finished: `abandon` that one instead. Supply the same `--session` as on acquire, or omit it on both commands. |
| `discard <clone-dir> <pool-dir> <name>` | Hard-reset and clean to throw away in-progress work. |
| `abandon <clone-dir> <pool-dir> <name>` | Remove a clone and its allocation record, keeping nothing, so the path can be acquired again: for a clone that cannot be released (unfinished, broken, or its directory already deleted, which leaves the path reserved). The next session listing prunes this allocation. |
| `validate <clone-dir> <pool-dir> <name> --commit <sha>` | Check the clone is clean and contains `<sha>`. Exits 1 on problems. |
| `retain <clone-dir> <pool-dir> <name> --namespace <ns> [--commit <rev>]...` | Retain commits from the clone (default its `HEAD`) under namespace `<ns>`, so they outlive its release. Prints each retained SHA. Fails on a commit neither the clone nor the pool's mirror has; warns that uncommitted changes are not kept. |
| `stage <clone-dir> <pool-dir> <name> (--namespace <ns> \| --commit <sha>...)` | Bring commits from the pool's mirror into the clone without moving its `HEAD`: each full `<sha>` (printed back; fails if the mirror does not have it), or every commit retained under `<ns>` and the namespaces nested in it (prints how many retained refs that is, warning when none). Success does not mean the commit is retained; `reachable` answers that. |
| `push <pool-dir> <name> --commit <sha> --branch <b>` | Push a commit the pool's mirror has to upstream branch `<b>`: create it if missing, otherwise fast-forward it under a lease. On success records `<sha>` in the merge ledger. Once it has read upstream's branch, prints one line, `<outcome> branch=<b> ...`; `created`, `pushed` and `already-at-tip` exit 0, while `not-fast-forward`, `lease-stale`, `ref-already-exists`, `target-branch-missing` and `other-git-error` exit 1. A failure before that (the mirror lacks `<sha>`, upstream cannot be read) prints only an error and exits 1. |
| `drop <pool-dir> <name> --namespace <ns>` | Drop every commit retained under `<ns>` and the namespaces nested in it. Ledger entries stay. |
| `reachable <pool-dir> <name> <sha>` | Print `held` (exit 0) if the pool durably holds `<sha>` — retained or in the ledger — or `not-held` (exit 1). |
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
- `RepoPool::with_upstream(url)` binds a handle to another source for its
  upstream operations (resolving, fetching, preflight and push) while
  sharing the pool's storage; see its rustdoc for what a bound handle
  resolves and how it serializes.
- `RepoPool::init(source_url, branch)` builds the mirror for a base branch,
  or for the source's default branch when `branch` is `None`.
- `RepoPool::record_merged(sha)` writes the durable
  `refs/retained/merged/<sha>` ledger entry for a merge result, fetching
  the commit first if the mirror lacks it.
- `RepoPool::retain_borrowed(namespace, sha)` anchors a commit the mirror
  already holds under another namespace, so it outlives the namespace
  that retained it first.
- `RepoPool::reachable(sha)` reports whether a ref points directly at a
  commit (`Held`) or not (`NotHeld`), and returns an error when it cannot
  tell.
- `RepoPool::resolve(refspec)`, `RepoPool::ensure_branch(branch)`,
  `RepoPool::clean()`.
- `RepoPool::reclaim_in(scope)` recovers verified allocations physically
  within a directory the caller knows is idle. See
  [crash recovery and record migration](docs/design.md#records-adoption-and-crash-recovery)
  for symlink handling and identity checks.
- `RepoPool::retain_commits(clone, namespace, &shas)` /
  `RepoPool::drop_retained(namespace)` — preserve in-progress commits
  across `release`. `retain_commits` requires an `AllocatedClone`
  handle (the source of the objects); the retained refs live in the
  mirror under the encoded namespace (see
  [Namespaces and ref names](docs/design.md#namespaces-and-ref-names)).
- `RepoPool::preflight_push_retained(sha, target_branch)` /
  `RepoPool::push_retained_to_upstream(sha, target_branch, expected_target_at)`
  — GitHub-style pre-merge check + atomic apply. Preflight snapshots
  upstream's current branch tip and checks fast-forward eligibility;
  push does a `--force-with-lease` compare-and-swap from the mirror to
  the handle's upstream (the mirror's `origin` when unbound). No clone is
  allocated, and no ref in the mirror changes. See
  [Pushing](docs/design.md#pushing) for the outcomes concurrent mergers
  see.
- `RepoPool::upstream_url()` — where the handle's upstream operations
  go: the bound source, or the mirror's `origin`.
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
  a verified allocation path across a process boundary. It refuses a
  clone whose allocation or `reuse_at` did not finish (see
  [crash recovery](docs/design.md#records-adoption-and-crash-recovery)).
- `RepoPool::discard(path)` throws away a clone that cannot be released
  (unfinished, broken, or already removed) together with its allocation
  record, so the path can be allocated again.
- `AllocatedClone` methods: `path`, `head`, `resolve`, `is_clean`,
  `has_uncommitted_changes`, `has_commit`, `reset_to`,
  `reuse_at(commit)`, `discard_changes`, `stage_retained_commit`,
  `stage_retained_namespace(namespace)`, `fetch(remote, refspec)`,
  `status`, `release`.
- `AllocatedClone::reuse_at(commit)` — re-base a live clone onto
  `commit` in place (fetching it if absent) so the same handle can be
  recycled for a new job without a `release` + `allocate` round-trip.
  It briefly locks for the anchor check and record updates and never
  renames the directory. Like `reset_to`, it discards uncommitted work.
  `reset_to` assumes the commit is present and takes no lock.
- `AllocatedClone::fetch(remote, refspec)` — run `git -C <clone>
  fetch <remote> <refspec>` against an arbitrary remote (URL, local
  path, or named remote already configured in the clone), for
  history the pool does not serve — e.g. a build sandbox fetching a
  PR head ref from a fork. The method does not add/remove remotes; named-
  remote management is the caller's responsibility.
- `AllocatedClone::status() -> Status` reports which paths changed.
  See the [`Status` rustdoc](src/lib.rs) for how paths are grouped.

Dropping an `AllocatedClone` without calling `release` leaves the
allocation record on disk, reserving the path; a later
`RepoPool::reclaim_in(scope)` covering its destination can sanitize and
recycle a verified clone.
Auto-release on Drop is intentionally not used because release can fail
(anchor mismatch, dirty tracked files) and callers should not ignore
those errors.

## Session ownership & the agent plugin

`acquire --session <id>` binds a clone to a caller-supplied ID, such as
an agent session or a CI job. Use the same ID for `release --session <id>`.
Anonymous clones use plain `acquire` and `release`. The session-aware library
methods are `RepoPool::allocate_for_session` and `AllocatedClone::release_for_session`.

Run `clone-pool sessions <id>` to find outstanding clones across pools.
Use the same `$CLONE_POOL_STATE_DIR` (default `~/.clone-pool/sessions`)
for acquisition and listing. See [session ownership](docs/design.md#session-ownership)
for ID rules, recovery and migration.

`plugin/` bundles this into an agent plugin for Claude Code and Codex: a
skill teaching the acquire/commit/retain/release workflow and how agents
hand commits to each other through a pool, plus hooks that give
every agent (and every subagent) its own owner id and block each one from
finishing while it still owns an unreleased clone. See
[`plugin/README.md`](plugin/README.md) for how it works and how to install
it.

## Caveats

**A clone cannot push to `origin`.** A clone's `origin` is the pool's
mirror, which refuses pushes so that nothing enters it outside clone-pool's
guarantees (see
[Present means complete](docs/design.md#present-means-complete)). Send work
upstream through the pool instead: `retain` it, then `push` it (or use the
push primitives above).

**Recycled slots aren't auto-evicted.** Their number tracks the peak of
concurrent allocations; when load drops for good, call
`RepoPool::clean()` (see [Eviction](docs/design.md#eviction)).

**An unbound `RepoPool::resolve` of a branch name can be stale**: it
returns the mirror's label for the branch, set when the branch first
landed. Use the SHA `RepoPool::ensure_branch(branch)` returns for
upstream's current tip. Allocating by a name or an abbreviated sha asks
origin, so it needs origin reachable. See
[Names and commits](docs/design.md#names-and-commits).

**Retained refs accumulate.** Retained commits stay in the mirror until
their namespace is dropped (`clone-pool drop` or
`RepoPool::drop_retained`, at job teardown)
and a `git -C <repo_dir>/pool.git gc --prune=now` runs. Run that only
while no clone-pool call is in flight against the pool; clone-pool does
not coordinate with an external `gc`. A gc also deletes any upstream
commit the pool fetched by sha that no ref reaches. See
[Retention](docs/design.md#retention) and
[Garbage collection](docs/design.md#garbage-collection).

See [src/README.md](src/README.md) for the API, internal modules and tests.

## License

Apache 2.0.
