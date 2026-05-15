# clone-pool

A small Rust library and CLI for managing a pool of reusable local git
clones. Allocating a clone is cheap: you get back either a recycled clone
(fast-forwarded to the requested commit if needed) or a fresh local clone
from a shallow template. Releasing a clone returns it to the pool for
reuse. This is useful when you need many short-lived working copies of
the same repo — e.g. build sandboxes, agent session directories, or
parallel CI workers.

## Install

```
cargo install --path .
```

This builds and installs the `clone-pool` binary into your Cargo bin
directory (usually `~/.cargo/bin/`).

## Pool layout

A pool directory holds one or more named repos. Each repo's state lives
under its own umbrella directory `<pool>/<name>/`:

```
<pool-dir>/
└── <name>/
    ├── template/      # shallow clone from the source URL
    ├── clones/        # recycled slots, numbered 0, 1, 2, ...
    │   ├── 0/
    │   ├── 1/
    │   └── ...
    ├── allocated/     # JSON record per live allocation (for crash recovery)
    ├── retained.git/  # bare retain repo for cross-release commit survival
    ├── anchor         # commit every released clone must contain
    └── lock           # flock target for serializing allocate/release/clean
```

Allocating a clone moves a slot from `clones/` to your destination path
(or fresh-clones from the template if no slots are free) and checks out
the requested commit. The first allocate writes `anchor` (the
template's HEAD at that moment); subsequent releases verify the clone
contains that commit, so a clone misrouted to the wrong pool is rejected
instead of silently parked as a recycled slot. Releasing then puts the
clone back as a new numbered slot after verifying there are no tracked
uncommitted changes.

Pool-level names (the `<name>` directory) carry no naming convention —
any identifier works. Internal subdirectories (`template/`, `clones/`,
`allocated/`, `retained.git/`) and files (`anchor`, `lock`) are
fixed-named; the umbrella keeps them from colliding with sibling repos.

## Quickstart

```bash
# Initialize a template from an existing local repo (or any URL).
clone-pool add /tmp/mypool myrepo https://github.com/foo/bar.git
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
| `add <pool-dir> <name> <url> [--branch <b>]` | Create the template for a new repo in the pool. |
| `ensure <pool-dir> <name> --branch <b>` | Ensure the template has branch `<b>` (fetches if missing). Prints the SHA. |
| `acquire <pool-dir> <name> <dest> --commit <sha>` | Allocate a clone at `<dest>`, checked out to `<sha>`. |
| `release <clone-dir> <pool-dir> <name>` | Return a clone to the pool's recycled slots. Fails on dirty tracked files. |
| `discard <clone-dir>` | Hard-reset and clean to throw away in-progress work. |
| `validate <clone-dir> --commit <sha>` | Check the clone is clean and contains `<sha>`. Exits 1 on problems. |
| `status <pool-dir>` | Show each template's HEAD and recycled slot count. |
| `clean <pool-dir> [<name>]` | Remove recycled slots for one repo or all repos. Templates are kept. |

Exit codes: `0` success, `1` operation failure, `2` bad arguments.

## Library use

```rust
use clone_pool::{allocate, ensure_pool_branch, release, repo_dir};
use std::path::Path;

let pool = Path::new("/tmp/mypool");
let rd = repo_dir(pool, "myrepo");

let sha = ensure_pool_branch(&rd, "https://github.com/foo/bar.git", Some("main"))?;

let session = Path::new("/tmp/work");
allocate(&rd, session, &sha)?;

// ... use the clone ...

release(session, &rd)?;
```

See `src/lib.rs` for the full API and tests.

## License

Apache 2.0.
