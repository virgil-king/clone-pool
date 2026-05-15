# clone-pool — Umbrella per-repo layout

Date: 2026-05-15
Status: implemented
Supersedes: pool-layout section of `2026-04-14-clone-pool-design.md`

## Summary

Replace the prefix-based pool layout (`pool/<name>/`,
`pool/<name>-clones/`, `pool/<name>-allocated/`) with a per-repo
umbrella directory that contains everything for that repo under fixed
internal names.

## Motivation

The prefix layout encoded pool-state semantics in filenames. Three real
problems followed:

1. **Collision footgun.** A template named `foo-clones` collided with the
   slot-dir naming convention. `clean --all` would strip `-clones` and
   ask `clean_clones` to remove `pool/foo-clones/` — which is the
   template itself. Silent data loss.
2. **Fragmentation.** Per-repo state was scattered across at least three
   sibling directories (`<name>/`, `<name>-clones/`, `<name>-allocated/`)
   plus several dot-files inside (`<name>-clones/.lock`,
   `<name>-clones/.anchor`, `<name>-clones/.retained.git/`). Adding a new
   piece of state meant picking another suffix or another dot-file.
3. **Coupled cleanup.** `clean_clones` deleted the slot dir including
   `.lock`, leaving the next allocator to create a fresh, uncoordinated
   lock file. The lock could not survive `clean`.

## New layout

```
<pool>/
└── <name>/
    ├── template/      # shallow template repo
    ├── clones/        # numbered recycled slots
    │   ├── 0/
    │   ├── 1/
    │   └── ...
    ├── allocated/     # one JSON record per live allocation
    ├── retained.git/  # bare retain repo for cross-release survival
    ├── anchor         # commit every released clone must contain
    └── lock           # flock target for serializing mutators
```

Pool-level names (`<name>`) carry no naming convention — any identifier
works. Internal subdirectories and files are fixed-named. The umbrella
keeps them from colliding with sibling repos.

`clean_clones` now removes only `<name>/clones/`. `anchor`, `lock`,
`retained.git`, and `allocated/` survive, so allocation records remain
recoverable across a recycled-slot wipe and the anchor stays in force
for misrouted-release defense.

## API changes

All public functions that previously took `pool_clones_dir: &Path` now
take `repo_dir: &Path` (which points to `<pool>/<name>`). Internally the
crate derives `template_dir(repo_dir)`, `clones_dir(repo_dir)`, etc.
from helpers exposed in the public surface for callers that need them.

| Function | Before | After |
|---|---|---|
| `clones_dir` | `(pool_dir, name) -> pool/<name>-clones` | `(repo_dir) -> repo/clones` |
| *(new)* `repo_dir` | n/a | `(pool_dir, name) -> pool/<name>` |
| *(new)* `template_dir` | n/a | `(repo_dir) -> repo/template` |
| *(new)* `allocated_dir` | derived from `pool_clones_dir`'s name | `(repo_dir) -> repo/allocated` |
| `allocate` | `(pool_clones_dir, pool_template, dest, sha)` | `(repo_dir, dest, sha)` (template derived) |
| `release` | `(clone_dir, pool_clones_dir)` | `(clone_dir, repo_dir)` |
| `clean_clones` | `(pool_dir, name)` | `(repo_dir)` |
| `read_pool_anchor` | `(pool_clones_dir)` | `(repo_dir)` |
| `write_pool_anchor` | `(pool_clones_dir, commit)` | `(repo_dir, commit)` |
| `retain_commits` | `(clone, pool_clones_dir, ns, shas)` | `(clone, repo_dir, ns, shas)` |
| `drop_retained_refs` | `(pool_clones_dir, ns)` | `(repo_dir, ns)` |
| `reclaim_orphans` | `(pool_clones_dir)` | `(repo_dir)` |
| `ensure_branch` | `(pool_template, branch)` | `(repo_dir, branch)` (template derived) |
| `ensure_pool_branch` | `(pool_template, source_url, branch)` | `(repo_dir, source_url, branch)` |
| `setup_session` | `(session, &[(name, template, clones_dir, sha)])` | `(session, &[(name, repo_dir, sha)])` |

The `allocated_dir` function previously returned
`pool/<name>-allocated` by stripping the `-clones` suffix from its
input; the two tests covering that suffix-strip logic
(`allocated_dir_strips_clones_suffix`,
`allocated_dir_falls_back_for_non_clones_name`) are removed because
the new `allocated_dir(repo_dir)` is a simple join with no parsing.

## Migration

Existing pools on disk use the old layout. The new code does not read
them. Callers with existing pools must either:

- Recreate the pool from source URLs (cheap — pool state is fully
  derivable), or
- Migrate manually:
  - `mv pool/<name>-clones/.retained.git pool/<name>/retained.git`
  - `mv pool/<name>-clones/.anchor pool/<name>/anchor`
  - `mv pool/<name>-clones/0 pool/<name>/clones/0` (and friends)
  - `mv pool/<name>-allocated pool/<name>/allocated`
  - `rm pool/<name>-clones/.lock` (will be recreated as `pool/<name>/lock`)

No automatic migration is shipped — the install base is small enough
(internal kbtz/skookum/council-skookum) that hand migration is
straightforward.

## CLI compatibility

The CLI surface is unchanged (`clone-pool add`, `acquire`, `release`,
`status`, `clean`, etc.) — only its internal path construction
changed. `clean` no longer needs the `-clones` suffix-stripping logic;
it iterates `pool/` and acts on every subdirectory that contains a
`template/` child. Adding a template inherits the same gate by virtue
of `cmd_add` creating `<repo_dir>/template/` from scratch.

## Test impact

54 library tests + 3 integration tests all pass against the new
layout. The two `allocated_dir_*` tests were removed (suffix-stripping
is gone). Every other test was updated to construct paths via the new
helpers (`setup_repo`, `template_dir`, `clones_dir`).

## Peer projects

`skookum` and `council-skookum` consume the crate's public API. They
need follow-up commits to switch from `pool_clones_dir` / `clones_dir`
to `repo_dir`. Plan for those updates is tracked separately.
