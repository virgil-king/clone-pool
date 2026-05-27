# clone-pool storage efficiency audit — 2026-05-26

Read-only audit of `clone-pool`'s git usage focused on disk-space efficiency.
Conducted against `main` at HEAD (post-#57 internal tracing) and the live pool
at `~/.council-skookum/pools/council-skookum/`. All `file:line` citations refer
to `clone-pool/src/lib.rs` unless noted.

## Summary

The current pool exhibits substantial storage waste in three load-bearing
places:

1. **Template is no longer shallow** despite the init intent. `shallow_clone`
   uses `--depth 1` but every subsequent SHA-resolve fetch omits `--depth`,
   which against a shallow repo implicitly deepens. The live template now has
   236 commits / 4.5 MB of ODB; it was meant to be ~1 commit.
2. **`retained.git` holds essentially the entire repo history.** The
   `retain_commits` push to retained.git includes all ancestors of every
   retained SHA. With retained.git starting empty, the first push delivers
   ~the whole repo. Live retained.git: 2772 in-pack objects, 237 commits
   reachable from each retained ref. Meant to hold ~3 WIP commits.
3. **Working clones don't share objects with template via alternates.** Plain
   `git clone <template> <dest>` initially hardlinks, but every subsequent
   fetch on either side produces an independent ODB copy.

Plus: **no GC runs anywhere.** Storage grows monotonically.

For the live pool against a 6.9 MB upstream, the disk shape is:
- template: 8.8 MB (working tree 2.6 MB + .git 6.2 MB)
- retained.git: 2.1 MB
- clones/0 (one recycled slot): 8.6 MB

For larger upstreams the absolute waste scales linearly with history depth.

## Storage facts (live pool)

### template/ (8.8 MB)
- `.git/objects/pack/`: 1.6 MB in 2 packs.
- 601 loose objects across 227 fanout dirs (~2.9 MB).
- 2409 in-pack objects per `git count-objects -vH`.
- **No `shallow` file. `git rev-parse --is-shallow-repository = false`.**
- 236 commits reachable from HEAD (full repo: 250).
- No `objects/info/alternates`.
- `[remote "origin"] url = /home/virgil/bare-repos/council-skookum;
  fetch = +refs/heads/master:refs/remotes/origin/master` (narrow refspec).

### retained.git/ (2.1 MB, bare)
- 1 pack (1.42 MB), 71 loose objects, 2772 in-pack objects.
- 3 refs under `refs/retained/pr-1/...`.
- 237 commits reachable from each retained ref.
- No alternates, no shallow.

### clones/0/ (8.6 MB on `du`, mostly hardlinked)
- 614 loose objects, 599 of which are hardlinked to template (same inode).
- 15 loose objects are independent (link count 1).
- 1 pack hardlinked to template's older pack.
- The "real" extra cost is the working tree (2.6 MB) + 15 unique loose
  objects + refs/hooks + any newer pack not present at clone time.
- No `objects/info/alternates`.

### Dedup summary
- template ↔ clones: hardlinked at clone-local time. Subsequent fetched
  objects on either side are independent.
- template ↔ retained.git: **zero sharing.** Different inodes.
- retained.git ↔ clones: none (retained.git is bare; clones fetch
  SHA-direct from it).

## Findings

### Critical / High

#### H1 — Shallow intent is silently undone by ref-resolve fetches
`shallow_clone` (lib.rs:514-526) sets `--depth 1`. `ensure_branch`
(lib.rs:549) uses `--depth 1`. But `resolve_input_to_sha` (lib.rs:809-817,
870-878) issues `git fetch --no-tags --no-write-fetch-head origin <sha>`
**with no `--depth`**. Against a shallow repo, undept-ed fetch implicitly
deepens to satisfy the request, and once enough refs have been resolved this
way the template ends up effectively unshallow.

Live pool corroborates: 236 commits, `is-shallow-repository = false`, no
`shallow` file.

Same omission in `prepare_clone` (lib.rs:1277), `reuse_at` (lib.rs:1560),
`AllocatedClone::fetch_from_template` (lib.rs:3137).

**Severity:** HIGH.
**Expected savings:** large for repos with deep history. Depth-1 would reduce
the live template's 4.5 MB of objects to roughly working-tree-size + a single
commit. For deep histories (10K+ commits) the savings scale proportionally.
**Fix:** pass `--depth 1` consistently to all template-origin fetches that
don't need ancestry, OR drop the shallow design and document non-shallow.

#### H2 — `retain_commits` accidentally backfills full history
`retain_commits` (lib.rs:1673-1681) pushes from a clone into `retained.git`
via `git push --no-verify <retain> <sha>:refs/retained/<ns>/<sha>` — no
`--thin`, no narrow refspec qualifications, no `--no-tags`.

Because retained.git starts empty, the first push of any SHA delivers all
reachable ancestors. The live pool confirms: 2772 in-pack objects, 237
commits per retained ref — essentially the whole repo, when the design intent
was to hold ~3 WIP commits.

**Severity:** HIGH.
**Expected savings:** large (retained.git could be ~10-100× smaller for
typical PR-WIP cases).
**Fix:** configure retained.git's `objects/info/alternates` to point at the
template's `.git/objects/` (see R5b below). Then the push only delivers
objects the alternate doesn't already cover.

#### H3 — No GC anywhere; storage grows monotonically
No matches for `gc`, `repack`, `prune`, `maintenance` in lib.rs.
Accumulators:
- Loose objects in template from every `--no-write-fetch-head` SHA fetch
  (never get packed).
- Working packs in clones from every `fetch <template>`.
- After a slot recycle, the slot retains all in-progress fetched objects
  (release does `reset --hard HEAD` + `clean -fdx`, which touch the working
  tree, not the ODB).
- retained.git accumulates objects across `drop_retained_refs` calls —
  `update-ref -d` only removes refs, leaving objects to be GC'd... except
  GC never runs.

**Severity:** HIGH for long-running pools; MEDIUM for short-lived dev
sessions.
**Fix:** schedule `git gc --auto` or `git maintenance run` periodically;
separately set `gc.auto = ...` in fresh repos.

#### H4 — `clone_local` doesn't use `--shared`
`clone_local` (lib.rs:496-507) runs plain `git clone <template> <dest>`.
Git's default is hardlink for local-path sources, which works initially but
new objects fetched into either side are independent copies.

**Severity:** HIGH for storage; MEDIUM for risk (cross-repo GC concerns).
**Expected savings:** substantial — `--shared` writes `objects/info/alternates`
pointing at the template, so clones cost only their working tree + new
commits, not a full ODB.
**Fix:** pass `--shared` to `git clone` in `clone_local`. Pair with GC
discipline (R3, R7).

### Medium

#### M1 — `release` does no GC / repack
`release` (lib.rs:1466-1512) does `reset --hard HEAD` + `clean -fdx` +
`strip_retained_refs`, then renames into `clones/<n>/`. After many cycles,
the slot accumulates loose objects from `prepare_clone` fetches. Never
consolidated.
**Fix:** optionally `git gc --auto` (gated by config thresholds) before
rename.

#### M2 — Retain-fetch refspecs don't bound by depth
`try_fetch_retain_only_commit_into` and `materialize_allocation` (lib.rs:1124,
1254, 1573) use `git fetch --no-tags <retain> <sha>`, which pulls all
reachable ancestors of `<sha>`. Combined with H2: on every
`retain_commits` → recycle cycle, retain-only commits and their full ancestry
flow into the recycled slot.
**Fix:** add `--depth=1` so the fetch is limited to the named commit when
the destination already has the parent.

#### M3 — Recycled slots are full copies, not slim sandboxes
Per H4. Each slot keeps its own ODB. With `--shared` (alternates), a slot
would be ~working-tree-sized rather than ~working-tree + ODB.

#### M4 — `clean_clones` only deletes recycled slots; ODBs never pruned
`Pool::clean_all` (lib.rs:1588-1595) aggregates over repos but never touches
template or retained.git's ODB. After many `drop_retained_refs` calls,
retained.git keeps unreferenced objects until manual `git gc`.
**Fix:** add `Pool::repack` or `RepoPool::gc` API for the consumer to call
from a maintenance loop.

#### M5 — `--no-tags` missing on several fetches
Inventory:
- `shallow_clone` (lib.rs:514): no `--no-tags`.
- `ensure_branch` (lib.rs:549): no `--no-tags`.
- `resolve_commit` step 2 (lib.rs:447): no `--no-tags`.
- `prepare_clone` (lib.rs:1277): no `--no-tags`.
- `reuse_at` (lib.rs:1560): no `--no-tags`.
- `AllocatedClone::fetch_from_template` (lib.rs:3137): no `--no-tags`.
**Fix:** add `--no-tags` consistently; possibly `--no-write-fetch-head` for
race safety.

### Low

#### L1 — Clones inherit ~64 KB of unused sample hooks
Each clone's `.git/hooks/` has the git template's `.sample` files. Across
many slots/repos, ~N × 64 KB.
**Fix:** `git clone --template=<empty-dir>` or post-clone removal.

#### L2 — `resolve_commit` step 2 lacks `--no-write-fetch-head`
lib.rs:447. May race FETCH_HEAD with concurrent fetches. Storage-tangential
but flagged.

#### L3 — `ensure_branch` creates a redundant local branch
lib.rs:550. The template now has both `refs/heads/<branch>` AND
`refs/remotes/origin/<branch>`. Double-tracking with no value.

#### L4 — `slot_id_for` doesn't resolve symlinks
Already documented in lib.rs:1824-1831. Not a storage concern; flagged for
the long-tail concern.

## Ranked recommendations (savings / cost)

### R1 — Working clones use alternates against template
Pass `--shared` to `clone_local` (lib.rs:496) OR write
`objects/info/alternates = <abs path to template>/.git/objects` after
clone, before any `git checkout`. Pair with R3.

**Savings:** large.
**Risk:** cross-repo GC corruption if template is GC'd while clones reference
it. Mitigate via `gc.auto = 0` on template (R7), OR schedule GC only when
zero clones are out (`Pool::repack_when_idle`).
**Surface:** clone-pool-internal; no consumer API change.

### R2a — Honor shallow consistently
Add `--depth 1` to fetches that lack it (`resolve_input_to_sha` lib.rs:812-817
+ 873-878, `prepare_clone` lib.rs:1277, `reuse_at` lib.rs:1560,
`fetch_from_template` lib.rs:3137; consider `resolve_commit` lib.rs:447).
Document the template as permanently shallow.

**Savings:** large for the template (3-5× shrink in the live pool).
**Risk:** callers that legitimately need ancestry (`is_ancestor_in`,
lib.rs:347) need explicit depth handling.

### R2b — Stop trying to be shallow (alternative to R2a)
Drop `--depth 1` from `shallow_clone` and `ensure_branch`, set
`single-branch = true` instead (the branch-specific refspec already implies
this). Document non-shallow.

**Recommendation:** R2a > R2b. Shallow is the right answer for "I just need a
checkout starting point."

### R3 — Add a `RepoPool::gc` / `repack` API
Internal. Shells `git gc --auto` (respects `gc.auto` threshold). Call from
`release` and/or from a maintenance loop. Pair with R1 (alternates +
release-time GC).

**Savings:** medium (compounds with R1/R2).

### R4 — `--no-tags` consistently
lib.rs:447, 549, 1277, 1560, 3137 — plus `shallow_clone` (lib.rs:516).
**Savings:** small-medium (depends on tag density).
**Cost:** trivial.

### R5b — `objects/info/alternates` from retained.git → template
At retained.git init time (lib.rs:1632-1644), write the alternates file
pointing at template's `.git/objects/`. Then `retain_commits` push delivers
only objects unique to the WIP commit; ancestry already in template via the
alternate is not transferred.

**Savings:** large in the live pool (retained.git drops from 2.1 MB to ~50 KB
of WIP-specific objects).
**Risk:** same cross-repo-GC concern as R1.
**Verification needed:** open question Q1 — does `git push --thin <retain>`
honor retained.git's alternates for thin-pack base calculation? If not, this
needs to be a `fetch` (not `push`) into retain to land objects.

### R6 — Trim per-clone hook overhead
`git clone -c init.templateDir=/dev/null` or post-clone
`rm -rf .git/hooks/*.sample`. Trivial.
**Savings:** small.

### R7 — Set `gc.auto = 0` on template (if alternates are in play)
Defensive default. Prevents template GC from orphaning alternates-borrowed
objects in retained.git / clones.

### R8 — Docs: symlink limitations on `Pool::open`
Cross-link from `Pool::open` / `RepoPool::open` to the symlink note. No
storage savings; pure docs.

## On unifying template + retained.git

The audit was instructed to consider unification. Options in order of
disruption:

### U1 — Alternates from retained.git → template (same as R5b)
Lowest disruption. Two repos remain on disk but retained.git is essentially
"template + refs/retained/**" via alternates. Preserves the API.
**Caveat:** open question Q1 — `git push <local-path>` thin-pack negotiation
with alternates needs verification.

### U2 — One bare repo with branch + retained refs
Replace `template/` (non-bare) + `retained.git` (bare) with a single bare
repo holding both `refs/heads/<branch>` AND `refs/retained/<ns>/<sha>`.
Working clones spawn via `git clone --shared`. Eliminates the duplicate ODB.
**Risk:** larger rewrite; touches `template_dir`, `retain_repo_path`,
`ensure_pool_branch`, `retain_commits`, `try_fetch_retain_only_commit_into`,
etc.

### U3 — Template is also bare
The current template has a working tree (2.6 MB of the 8.8 MB pool). Nothing
in the code USES the template's working tree — `clone_local` clones from
`<template>` which works against a bare repo. Going bare for the template
saves 2.6 MB in the live pool. Then U2 falls out naturally.

**Note:** U1/R5b lose value if U2 lands. They're alternate paths to similar
savings. The maintainer needs to decide which fork.

**Aside:** U3 alone is a small change (drop the working-tree checkout in
`shallow_clone`/`ensure_pool_branch`; clone_local already works against a
bare source) with substantial savings, and is orthogonal to U1/U2.

## Open questions

### Q1 — `git push --thin <retain>` and alternates
Does push consult retain's `objects/info/alternates` to compute the
thin-pack base set? Git's push protocol typically computes the base from
receiver-advertised refs; alternates may or may not factor in. Empirical
test needed. If thin-via-alternates works, R5b is essentially free; if not,
R5b requires `fetch` (not `push`) into retain.

### Q2 — `--shared` clone correctness across pool moves
A `--shared` clone uses absolute paths in `objects/info/alternates`. If
the pool root is moved on disk (backup/restore, container layout change),
slots break. Current code uses absolute paths everywhere, so moves are
already fragile, but worth confirming.

### Q3 — `--no-write-fetch-head` and FETCH_HEAD-fallback resolution
`resolve_commit` step 2 uses FETCH_HEAD as a fallback (lib.rs:463). If
`--no-write-fetch-head` is added to that fetch, the fallback breaks. Audit
recommends splitting "resolve via origin" and "resolve via FETCH_HEAD" intent.

### Q4 — `git clone --shared` followed by `git fetch` in the clone
When a `--shared` clone fetches from origin (the template), does it re-pack
into local objects, breaking alternates dedup? Verification needed; if so,
callers should never `fetch origin` from an allocated clone (use
`fetch_from_template` only) — the API can enforce this.

### Q5 — Empirical: how did the live template become 236 commits?
Strong code-level inference: undept-ed fetches via `resolve_input_to_sha`.
Empirical confirmation needed: bootstrap a fresh shallow pool, allocate a
clone at a non-tip SHA, observe `shallow` file disappearance + commit count
growth.

## Audit sandbox note

The audit was instructed to bootstrap a fresh pool in a tempdir for empirical
verification. The execution sandbox denied `mkdir` / `mktemp` outside the
project tree. The audit instead read the live pool exhaustively
(size composition, inode-level link counts, ref enumeration, commit-count
comparison vs upstream, alternates / shallow file presence) and
cross-referenced against the code. Findings tagged "confirmed" were observed
in the live pool or in the source; findings with "would" / "should" framing
are inferred from code without empirical verification.

## Key files

- `clone-pool/src/lib.rs` — single-file crate.
- `clone-pool/src/main.rs` — CLI; no additional git invocations.
- Live audit subject: `~/.council-skookum/pools/council-skookum/`.
- Upstream reference: `/home/virgil/bare-repos/council-skookum` (250 commits,
  6.9 MB).
