# clone-pool — Design

Date: 2026-04-14
Status: approved (pool-layout section superseded by
`2026-05-15-umbrella-layout.md`; allocation-tracking and pool-anchor
machinery added later, see `2026-05-14-review-findings.md` C0 /
C-persist)

## Summary

`clone-pool` is a standalone Rust crate and CLI that manages a pool of
reusable local git clones. It is extracted from `kbtz-clone-pool` in the
kbtz repository, where it supported fast session spin-up for orchestrated
agent workflows, and re-packaged for independent use.

The library provides commit-addressed allocation and release of clones from
a per-repo pool directory. The CLI exposes these operations as simple
commands for scripts, humans, and other tools that don't need to pull the
library in as a dependency.

## Goals

- Ship a small, self-contained crate that any Rust project can depend on
  without transitively pulling in kbtz.
- Ship a CLI that exposes the same functionality for ad-hoc use, bash
  scripts, and non-Rust consumers.
- Preserve the behaviour and tests of the existing `kbtz-clone-pool`
  crate. This is an extraction, not a rewrite.

## Non-goals

- Modifying kbtz to depend on the new crate. That is a separate task.
- Cross-machine / NFS pools. Locking uses `flock(2)`, which is a
  same-host primitive; pools on network filesystems are unsupported.
- Windows support. Locking uses a POSIX primitive; non-unix targets
  don't compile.
- Publishing to crates.io or adding CI. The repo is local-only for now
  (no GitHub remote).

## Concurrency

Multiple processes may use the same pool safely. Each repo's recycled
slots directory holds a hidden `.lock` file; mutating operations
(`allocate`, `release`) acquire an exclusive advisory `flock` on it
before scanning or renaming slots, and release it when the operation
returns. The lock is file-descriptor-scoped, so it's released
automatically on process death.

`clean` is exclusive with respect to itself and to `allocate` / `release`
(it also takes the lock), but because it removes the clones directory
including the lock file, callers should ensure no other operations are
pending on the same repo when `clean` runs. Read-only operations
(`status`, `validate`) don't lock — they return a best-effort snapshot.

## Source

Library code is extracted verbatim from commit `86b1838` on the
`council-leader-no-premature-merge` branch of `~/kbtz`
(`kbtz-clone-pool/src/lib.rs`), with targeted changes listed below.
Two helpers are ported over from `kbtz-council/src/git.rs` at the same
commit: `shallow_clone` and `ensure_pool_branch`.

Not ported:

- `clone_from_pool` — trivial wrapper over `clone_local`.
- `fetch_branch` — moves branches between session clones; a
  council-specific orchestration concern, not a pool concern.

## Pool layout

A pool directory contains one or more named repos. For each repo `<name>`:

- `<pool_dir>/<name>/` — the template repo (shallow clone from the
  source URL). This is what recycled slots and fresh clones copy from.
- `<pool_dir>/<name>-clones/` — recycled slots, named `0`, `1`, `2`, ...
  Each slot is a full clone (not shallow), left in a clean state at
  whatever commit its previous user left it on.

Allocation moves a slot out of `<name>-clones/` into the destination path
and fast-forwards it to the requested commit (fetching from the template
if the commit isn't already there). When all slots are in use, allocation
falls back to a fresh clone from the template.

Release moves a clone back into `<name>-clones/` as a new numbered slot,
after verifying no tracked files are dirty. Untracked files are cleaned.

## Crate structure

Single crate at `~/clone-pool/`:

```
~/clone-pool/
├── .gitignore          # /target (Cargo.lock kept — binary convention)
├── Cargo.toml
├── LICENSE             # Apache 2.0 (copied from kbtz)
├── README.md
├── docs/
│   └── 2026-04-14-clone-pool-design.md   # this file
└── src/
    ├── lib.rs          # library
    └── main.rs         # CLI
```

`Cargo.toml`:

```toml
[package]
name = "clone-pool"
version = "0.1.0"
edition = "2021"
license = "Apache-2.0"

[dependencies]
clap = { version = "4", features = ["derive"] }

[dev-dependencies]
tempfile = "3"
```

## Library API

All functions live in `src/lib.rs`. Errors are `std::io::Error`.

### Git utilities (pool-agnostic)

```rust
pub fn is_clean(dir: &Path) -> io::Result<bool>;
pub fn has_commit(dir: &Path, commit: &str) -> io::Result<bool>;
pub fn has_uncommitted_changes(dir: &Path) -> io::Result<bool>;
pub fn resolve_commit(dir: &Path, refspec: &str) -> io::Result<String>;
pub fn reset_to(dir: &Path, commit: &str) -> io::Result<()>;
pub fn discard_changes(dir: &Path) -> io::Result<()>;
pub fn clone_local(source: &Path, dest: &Path) -> io::Result<()>;
pub fn shallow_clone(source: &str, dest: &Path, branch: Option<&str>) -> io::Result<()>;
```

`shallow_clone` takes `source: &str` (not `&Path`) so it can accept both
local paths and URLs like `https://github.com/foo/bar.git`. This is a
correctness fix relative to the council version, which typed it as
`&Path` and then converted to `&str` at the call site — fine for local
paths but lossy for non-UTF8 paths and semantically wrong for URLs.

### Pool management

```rust
pub fn clones_dir(pool_dir: &Path, repo_name: &str) -> PathBuf;

pub fn ensure_pool_branch(
    pool_dir: &Path,
    source_url: &str,
    branch: Option<&str>,
) -> io::Result<String>;

pub fn allocate(
    pool_clones_dir: &Path,
    pool_template: &Path,
    dest: &Path,
    base_commit: &str,
) -> io::Result<()>;

pub fn release(
    clone_dir: &Path,
    pool_clones_dir: &Path,
) -> io::Result<()>;
```

`release` is the renamed `recycle` from the council version. The old name
was ambiguous about direction (does it take from the pool or return to
it?); `release` pairs with `allocate` and is unambiguous. Function body
is otherwise unchanged.

### Multi-clone orchestration (library-only, no CLI surface)

```rust
pub fn setup_session(
    session_dir: &Path,
    repos: &[(&str, &Path, &Path, &str)],
) -> io::Result<()>;

pub fn remove_clones(
    session_dir: &Path,
    repo_names: &[&str],
) -> io::Result<()>;

pub fn validate_clones(
    session_dir: &Path,
    repos: &[(&str, &str)],
) -> io::Result<Vec<String>>;
```

These stay in the library because they have clear programmatic value
(setting up a multi-repo workspace atomically), but they're tied enough
to a specific session-dir layout that a CLI command surface would be
awkward. Programmatic consumers can call them directly.

## CLI

Binary name: `clone-pool`. Uses `clap` v4 derive.

```
clone-pool add <pool-dir> <name> <url> [--branch <branch>]
    Initialize template at <pool-dir>/<name> via shallow clone from <url>.
    Errors if the template already exists. Prints the resolved commit SHA
    to stdout.

clone-pool ensure <pool-dir> <name> --branch <branch>
    Ensure the template has <branch> (fetches it if missing). Prints the
    resolved SHA. Errors if the template doesn't exist — use `add` first.

clone-pool acquire <pool-dir> <name> <dest> --commit <sha>
    Allocate a clone at <dest>, checked out to <sha>. <dest> must not
    already exist; its parent directory must exist. Uses a recycled slot
    if one exists (preferring one that already contains <sha>); otherwise
    fresh-clones from the template.

clone-pool release <clone-dir> <pool-dir> <name>
    Return <clone-dir> to the pool's recycled slots. Fails if tracked
    files have uncommitted changes. Untracked files are cleaned.

clone-pool discard <clone-dir>
    Hard-reset + clean to throw away in-progress work. Useful before
    release when a session failed.

clone-pool validate <clone-dir> --commit <sha>
    Print a newline-delimited list of problems (empty = valid). Exit 0
    if valid, 1 if problems found.

clone-pool status <pool-dir>
    Human-readable report: for each <name> in the pool, show template HEAD
    commit and recycled slot count.

clone-pool clean <pool-dir> [<name>]
    Remove recycled slots for <name>, or for all repos if omitted. Leaves
    templates untouched.
```

### Exit codes

- `0` — success
- `1` — operation-level failure (e.g. dirty clone on release, missing
  template on ensure)
- `2` — argument / usage errors (clap default)

Error messages go to stderr; normal output (SHAs, status reports) goes
to stdout.

### Not exposed as CLI commands

- `setup_session`, `remove_clones`, `validate_clones` — multi-clone
  orchestration, library-only.

## Tests

The 13 existing tests from `kbtz-clone-pool/src/lib.rs` port over
unchanged except for the `recycle → release` rename. New tests are added
for the ported helpers:

- `shallow_clone` with and without `--branch`
- `ensure_pool_branch` initial creation, branch-already-present,
  branch-missing-fetch paths

CLI smoke-test is manual: documented in the closure condition below.

## Closure plan

Per the kbtz task protocol for a local-only repo:

1. Initial commit on `main` contains repo scaffolding only: `.gitignore`,
   `LICENSE`, and this design spec. The spec has already been approved
   in the brainstorming conversation, so no separate review cycle is
   needed for this commit.
2. All implementation work happens on a feature branch
   `clone-pool-extract` in a worktree.
3. `cargo test` and `cargo clippy -- -D warnings` must pass.
4. Manual CLI smoke-test end-to-end: `add` → `ensure` → `acquire` →
   (modify) → `release` → `status` → `clean`, using a throwaway local
   source repo.
5. Show `git diff main..HEAD` and the README for user review.
6. Wait for user approval before fast-forward-merging the feature
   branch to `main`, cleaning up the worktree, and calling `kbtz done`.
