# clone-pool + curia — Write-through commit ledger & full-ODB read view

Date: 2026-06-28
Status: proposed — adversarially audited, then a simplification audit (v2, warm
reuse + 10GB held as hard requirements) **settled the design**: a **unified
non-shallow bare mirror + today's hardlink warm slots + native worktree read
view** (see "Settled design" below). The namespace fix (G1) has **landed on
curia main**; the layout-independent gaps (G4, G5, G7, G9, G10) must land
regardless of layout.
Companion to: `2026-05-17-retained-objects.md`, `2026-05-26-storage-audit.md`,
`2026-04-14-clone-pool-design.md`

> **Historical design record — not current-behavior documentation.** This
> file captures the decision and the alternatives weighed at the time; it is
> not rewritten as the code evolves. For what the code does **now** — the
> unified layout and its public API (`init_unified`, `record_merged`,
> `retain_borrowed`, `read_worktree` / `remove_read_view` / `prune_read_views`,
> `reachable`, `is_unified`) — see `README.md` and the rustdoc. The "Settled
> design" section immediately below is the chosen outcome; the later
> "Design A" / "Design B" / `--shared` explorations are **superseded and
> non-normative**. Some illustrative ref paths here (e.g.
> `refs/retained/wip/<scope>/<sha>`) are aspirational: the implementation
> anchors WIP under the caller's job namespace directly
> (`refs/retained/<namespace>/<sha>`).

## Settled design (simplification audit v2)

A simplification audit (warm recycled-slot reuse + 10GB/build-cache repos held as
**hard, non-negotiable requirements**; only the object-store/read-view axis up
for minimization) settled the design. Unanimous across readers, synthesis, and a
3-lens judge panel:

**Recommended: one unified non-shallow bare mirror + today's hardlink warm slots
+ native worktree read view.**

1. **One non-shallow bare mirror per repo** — single ODB holding
   `refs/remotes/origin/*` tips + `refs/retained/wip/<scope>/<sha>` + the durable
   `refs/retained/merged/<sha>` ledger. Collapses `template/` + `retained.git/`.
   All six object-store complexity sources (the two-repo split, the
   template↔retained alternate, shallow, graft synthesis, the read-view lending
   anchor, the retain-hit fetch path) were verdict **DROP** — confirmed simpler
   with no lost capability. Shallow is already *de-facto inert* in the live pool
   (236 commits, no shallow file, ~4.5 MB `.git` vs a 10GB working tree), so
   dropping it mostly acknowledges reality and deletes the graft-bug source.
2. **Warm slots = today's `clone_local` hardlink clones** (plain `git clone`,
   **no `--shared`** — which is what ships today, so *zero new code*), recycled
   via `reuse_at` + `clean -fd` (build cache preserved). A hardlink slot has a
   private writable ODB (write-isolation stronger than `--shared`) and is
   **GC-independent of the mirror**.
3. **Read view = native `git worktree --detach` off the non-shallow mirror** — no
   graft synthesis, no lending anchor.
4. **Capacity-cap + disk-floor ON** at 10GB/slot (flip the `None,None` at
   `curia host.rs:522` / `project.rs:723`); more load-bearing here as the
   archive-drag backstop.
5. **Merge/ledger:** compute FF/rebase in a scratch clone, push to the dev bare,
   **sha-direct fetch the (possibly GitHub-created) merge oid into the mirror**
   before `record_merged` → `update-ref refs/retained/merged/<sha>`.

**`--shared` is explicitly rejected as non-minimal** (this refines the provisional
plan, which had reached for it): on this profile it shares a ~4.5 MB `.git` that
hardlinks already share via inodes for free, while introducing a
silent-corruption-under-concurrency invariant (mirror GC during a live slot is
fatal → `gc.auto=0` + borrower-counting idle GC + read-only mirror mount) and
making the sibling-borrowed-base case (G8) *worse* than today. Hardlink slots make
that whole invariant and G8 **vanish**.

**Must land regardless of layout** (not differentiators): G4 (fetch merge oid
before the ledger), G5 (dependent anchors its own borrowed stacked base), G7
(make `tip_worktree` non-fatal on a deleted topic branch), G9 (per-reader
collision-free read-view worktree path), G10 (typed Held/NotHeld reachability
gate). **G1 (namespace scope-qualification) has landed on curia main.**

**Single biggest risk — archive-drag:** a new hardlink slot copies all mirror
objects incl. the growing ledger; cheap via inodes until a slot-internal repack
degrades hardlinks to full copies. **Bounded** (the cap limits slot count; warm
reuse means slots are created seldom) and **fails loud** (disk pressure via the
disk-floor, never silent corruption). Mitigate: never `git fetch`/auto-gc *inside*
a slot (use `reuse_at` only); operator-repack the mirror at idle. If it ever
bites hard, the principled escalation is a **second bare store slots never clone
from** (the template/retained split *earning its keep*) — **not** `--shared`.

### Agent isolation & threat model

The threat being defended against is **accidental modification of git data by an
implementer agent — not a concerted attack.** Right-sized accordingly:

- **Clones, not worktrees** give the structural guarantee for free: an agent's git
  operations write to its **own slot's** object store, never the mirror (verified
  — a slot commit leaves the mirror's objects/refs untouched). A worktree, by
  contrast, *must* write the shared store to function, so it could never be
  protected. This is the load-bearing property and it holds regardless of sandbox
  details.
- **Keep the mirror read-only to agents.** The agent never needs to write it —
  clone, commit, checkout, read, and reuse-fetch all work against a fully
  read-only mirror (verified); only the *pool's* trusted writes (retain WIP,
  ledger `update-ref`, fetch new origin shas) need it writable, and those run
  outside the agent sandbox. Claude Code's **path-based** sandbox
  (bubblewrap/Seatbelt; `denyWrite` the pool tree) is **adequate for accidental
  writes** — a stray `rm`/redirect at the mirror path is blocked. Git also stores
  loose objects `0444` and never rewrites them in place, so accidental corruption
  essentially cannot occur.
- **Explicitly out of scope:** a *deliberate* agent corrupting the mirror via the
  hardlink-inode backdoor (`chmod`-then-overwrite a shared object file inside its
  own slot — the slot's objects share inodes with the mirror's). Claude Code's
  sandbox is path-based and self-described as "not a complete isolation boundary"
  (and defaults to retrying a failed write *unsandboxed*), so it does **not**
  hard-stop this. We accept that. The escalation lever, if the threat model ever
  hardens, is **OS-level uid ownership** (implementer = unprivileged uid; mirror
  objects = pool-owned `0444`), which protects the inodes via kernel permissions
  regardless of the sandbox's path rules — not required for the
  accidental-modification model, and it would constrain slot+mirror to one
  filesystem (hardlinks are filesystem-local).

Net: clones (not worktrees) + a read-only-to-agent mirror + git's immutable
`0444` objects make *accidental* git-data modification a non-issue; we
deliberately do not engineer against concerted attacks.

The rest of this doc (Designs A/B, the invariants, the G-gap details, migration)
is the analysis that led here; the section above is the conclusion.

## Summary

A curia manager cannot reliably read or verify a commit that one of its own
jobs produced — not a mid-flight artifact, and not even the sha it just
merged, "least of all on a topic branch." The manager's read view is a
`git worktree` checked out off the pool's **shallow (depth-1) template**, whose
object database holds essentially one commit (the current branch tip) and does
**not** share storage with `retained.git`, where every job artifact and
merge-result actually lives.

This doc proposes making clone-pool the **write-through record of every commit
curia emits**, and repointing the manager read view so it spans the pool's full
object store. Concretely:

1. **Write-through merge ledger** — on every successful merge (fast-forward
   *and* auto-rebase), record the merged sha durably in `retained.git` under
   `refs/retained/merged/<sha>`. Today's retention of merge results is either
   destroyed at job teardown (FF case) or survives only as an accidental leak
   (rebase case); neither is a durable record.
2. **Full-ODB read view** — give `retained.git` an `objects/info/alternates`
   pointing at the template, and root the read-view worktree in `retained.git`
   instead of the template. That single worktree can `git show`/diff the branch
   tip (borrowed from the template via the alternate) **and** any retained sha
   (artifact, in-flight, or merged) — with no advance knowledge of which sha.

Both halves are empirically validated (see [Mechanism](#mechanism-empirically-validated)).
The ledger is **durable by design** (it is the record); growth is reclaimed by
the operator's existing `git gc` story, not auto-pruned.

## Motivation

clone-pool's PR workflow has the manager hand work to implementer jobs, then
inspect what came back: read the artifact a job produced, diff it against the
target, verify the sha that landed on merge. The dispatch-invariant machinery
(`curia/src/services/dispatch_invariant.rs`) literally instructs the agent to
`git show <sha>` / `git diff` against a provided read path.

But the read path can't see the shas in question. Walking the actual data flow
(file:line against the repos at HEAD on 2026-06-28):

### Where each commit curia emits actually lives

| Commit curia emits | Pushed to dev bare? | In `retained.git`? | Readable from manager read view? |
|---|---|---|---|
| Implementer artifact (mid-flight, AskManager yield) | no | yes, ns `pr-{n}` | **no** |
| **FF merge** result (== artifact sha) | yes (origin) | yes under `pr-{n}` — **dropped at teardown** | only if it is the *current* tip |
| **Auto-rebase** merge result (sha-Y) | yes (origin) | yes under `merge-autorebase` — **never dropped (leak)** | only if it is the *current* tip |

Sources:
- Artifact retained under `pr-{n}`:
  `curia/src/workflows/pr/scope_kinds/pr_job.rs:743` (`retain_namespace = format!("pr-{pr_n}")`),
  applied at release in `activities.rs:547`.
- That namespace dropped at teardown:
  `pr_job.rs:1916` (`namespace: format!("pr-{pr_n}")` passed to `DropRetainedRefsActivity`).
- FF push of the artifact sha: `curia/src/services/merge/mod.rs:607-624` →
  `push_blocking` → `RepoPool::push_retained_to_upstream` (`mod.rs:908`).
- Auto-rebase produces a new sha-Y and retains it under `merge-autorebase`:
  `mod.rs:1201` (`real_rebase`) and `mod.rs:1210`
  (`pool.retain_commits(&clone, "merge-autorebase", ...)`); pushed at `mod.rs:848`.
  This namespace is never dropped — every rebase merge leaks one ref forever.

### Why the read view can't see them

`RepoPool::tip_worktree` (`clone-pool/src/lib.rs:1112`) builds the read view as
`git worktree add --detach` **off the template**, "sharing the template's object
store." The template is a depth-1 shallow clone (`shallow_clone`, `lib.rs:789`;
the live template is shallow with one reachable commit). So the worktree's ODB
holds the tip commit and nothing else:

- **Older shas** — cut by the shallow boundary; `git show <older-sha>` fails.
- **Shas on other topic branches** — never fetched into the template; absent.
- **Anything in `retained.git`** — a *separate object store* (the 2026-05-26
  storage audit confirms template ↔ retained.git have "zero sharing, different
  inodes"). Artifacts and merge-results are invisible regardless of branch.

Curia (`curia/src/workflows/pr/activities.rs:1071-1129`,
`ResolveRepoReadPathsActivity`) calls `pool.tip_worktree(&branch)` per repo and
hands the resulting `RepoReadPath` (`types.rs:86-100`) to the manager. The path
is real, but it can only answer "what is the tip right now," not "show me the
sha my job merged three merges ago, on branch `feat/x`."

The net effect: the system's own record of the commits it produced is not
durable (FF retention dies at teardown) and not readable (separate, shallow
ODB). This is the gap #100 ("read-only repo access via SHAs against the unified
bare") set out to close but only partly shipped, as a single-branch tip
worktree.

## Goals / non-goals

**Goals**
- Every commit curia merges is recorded durably in the pool, addressable by sha.
- A single read view can `git show`/diff any such sha, on any branch, with no
  advance knowledge of which sha — including the in-flight artifact case.
- Reuse the existing, tested clone/resolve/allocate paths; minimal blast radius.
- Preserve the invariant that working clones never inherit other jobs' WIP refs.

**Non-goals**
- Not changing the merge *policy* (FF / trivial-auto-rebase / escalate stays).
- Not making the read view writable or allocation-tracked.
- Not auto-pruning the ledger (it is the durable record; GC is operator-driven).
- Not solving general retain-repo GC automation (still the audit's open H3).

## Mechanism (empirically validated)

Two git facts the design rests on were verified in a sandbox (depth-1 shallow
template, mirroring the live pool):

1. **`git push` honors the *receiver's* alternates for thin-pack base
   computation** — settling the storage audit's open question Q1. Pushing one
   WIP commit into a `retained.git` that has `objects/info/alternates →
   template` transferred **3 objects** (the commit + its tree + blob); the same
   push into a `retained.git` with no alternate transferred **6** (it backfilled
   the shallow-boundary parent because the empty receiver advertised nothing).
   `git receive-pack` advertises the alternate's objects as `.have`, so the
   sender sends only what's unique to the new commit. retained.git stays slim
   (the audit's R5b, for free).

2. **A `git worktree add --detach` off the *bare* `retained.git`** (carrying
   `alternates → template`), checked out at the branch tip, can reach **both**
   the tip (via the alternate) and an arbitrary retained sha on no branch (from
   retained.git's own objects).

   **⚠ Corrected by the audit (finding `readview/shallow-graft`).** My original
   check used `cat-file -t` (object *existence*) — which passes — and I wrote
   this up as "can `git show` both." That was wrong: `git show`/`git log`/`git
   diff` *traverse* to the parent, and **`objects/info/alternates` does not carry
   the lender's shallow graft** (`template/.git/shallow`). So a read view
   borrowing a *shallow* template doesn't know the tip is a shallow boundary,
   tries to read the (absent) parent, and hard-errors `fatal: unable to parse
   commit`. The audit *verified a fix*: synthesize retained.git's own graft —
   write the resolved tip into `retained.git/shallow` (unioned with the
   template's `shallow`) before `worktree add` — after which `git show <tip>`,
   `git log`, and `git rev-list` all succeed. This is folded into the revised A2
   below, and the test plan now asserts `git show` *succeeds* (not merely that
   the worktree dir exists). The lesson: test the operation the contract
   promises, not a cheaper proxy for it.

## Scopes, invariants & scenarios (audit foundation)

This section is the verified foundation a 32-agent adversarial audit produced
(verify cardinalities → state invariants → exhaustive scenario matrix → attack
the design, each finding independently re-verified against code). It exists
because the first draft asserted behavior from memory and a happy-path mental
model; the design below must satisfy *these* invariants, checked against *this*
matrix.

### Verified cardinalities (the shared resources that bite)

- **`retained.git` is per-repo and SHARED** (`~/.curia/pools/<repo>/retained.git`,
  `node_paths.rs:180`; `clone-pool lib.rs:92`). Every project, sub-project, and
  manager targeting repo R writes into the *one* `retained.git` for R (N:1). Its
  only internal partition is the retain namespace string.
- **`pr_n` is NOT unique within that scope.** It is a per-dispatch-loop counter
  restarting at 0 per project/sub-project (`dispatch.rs:331,1224`), and a
  sub-project is handed the parent's `RepoPool` (`dispatch.rs:285`) — so it
  shares the same `retained.git` while running its own `pr_n`. Two dispatch loops
  on repo R both mint `pr-1`, `pr-2`, … into one store.
- **The asymmetry that caused the bugs:** the PR-job *filesystem* path is
  project/node-qualified (`project_dir(project)/pr-<n>`, `node_paths.rs:122`),
  but the *retain namespace* is the bare `format!("pr-{pr_n}")`
  (`pr_job.rs:760`), and `merge-autorebase` is a literal constant
  (`merge/mod.rs:1210`). Neither carries the discriminator the filesystem relies
  on for uniqueness.
- **The merged ledger key is the sha** — content-addressed, so it is
  collision-safe across projects by construction (the one part of Design A the
  audit cleared unconditionally).

### Invariants the design must satisfy

- **INV-1 (anchor-until-released):** every sha a manager or sibling/stacked job
  may later read or re-allocate stays anchored by ≥1 ref until its *last
  dependent* releases it.
- **INV-2 (teardown-isolation):** a job's teardown may delete only refs it
  *exclusively owns* — never a ref another live job or another project depends on.
- **INV-3 (namespace-unique-in-repo-scope):** every retain namespace key is
  unique across *all* projects/jobs sharing the repo's `retained.git` — it must
  carry a globally-unique discriminator or be content-addressed.
- **INV-4 (write-through ledger):** every merged sha (FF, auto-rebase, *and*
  topic-branch landing, *all backends*) is recorded under a ref no teardown ever
  drops, addressable by sha, for the life of the pool.
- **INV-5 (read-view complete & loud):** the read view can show any durably-held
  sha with no advance knowledge of which; a read of a *not*-held sha fails
  *loudly* (guarded permanent error), never silent `fatal: bad object`.
- **INV-6 (no WIP leak into clones):** a freshly allocated clone never inherits
  another job's retained refs (validated earlier: plain `git clone` copies only
  `refs/heads/*`).
- **INV-7 (GC-safety under alternates):** no GC of a lender (template under the
  alternate; any `--shared` source) may prune an object a borrower still
  references.

### Scenario × read-moment matrix (Design A as drafted)

| Flow × read-moment | durable | viewable | collision-safe | note |
|---|---|---|---|---|
| Implementer artifact (mid-flight) × read view | cond. | yes | **no** | retained-rooted view sees it (A fix), but only under droppable `pr-{n}`; namespace unqualified |
| FF merge (== artifact) × read view | yes | yes | cond. | ledger fixes it; but `record_merged`'s `has_commit` reads the droppable `pr-{n}` ref → a cross-project drop before record can null it |
| Auto-rebase (sha-Y) × read view | yes | yes | **no** | ledgered, but A's proposed *teardown-drop of the `merge-autorebase` constant* deletes every concurrent job's in-flight rebase ref — **a new bug A introduces** |
| **Topic-branch landing** × read view + stacked re-alloc | cond. | yes | cond. | landed sha is ledgered + on `origin/T` (OK); **non-merged intermediates** on T are only under `pr-{A}` → gone at producer teardown |
| AskManager yield × read view | cond. | yes | **no** | yielded artifact's **only copy** is under `pr-{n}`; a same-`pr_n` job in another project drops it → resume can't re-stage |
| Abandoned/cancelled × post-mortem read | **no** | **no** | **no** | artifact dropped on every terminal outcome, never ledgered → manager hits `bad object` inspecting *why* it was abandoned |
| Two concurrent jobs, same repo × any | cond. | cond. | **no** | shared `pr_n` subtrees collide; both write the `merge-autorebase` constant |
| **Two projects sharing one `retained.git`** × teardown + read | **no** | **no** | **no** | **headline defect:** Project A's `drop_retained("pr-1")` deletes Project B's `refs/retained/pr-1/*` |

## Design A — incremental (recommended)

> **⚠ The audit confirmed Design A's *direction* (one-directional alternate +
> retained-rooted read view + sha-keyed ledger) but surfaced **10 confirmed
> gaps** that make the sketch below incorrect as written. The revisions are
> required, not optional — see [Confirmed gaps & required
> fixes](#confirmed-gaps--required-fixes-g1g10). The biggest, **G1**, is a
> pre-existing correctness bug independent of this work.**

Keep the template and `retained.git` as two repos, joined by a one-directional
alternate, and move the read view onto `retained.git`. Three small additions; no
existing code path changes shape.

### A1 — `retained.git` borrows the template's objects (alternate)

At `retained.git` init (first `retain_commits`, `lib.rs:2371-2384`) — and
whenever the read view lazily creates it — write:

```
<repo_dir>/retained.git/objects/info/alternates
    = <abs path to>/<repo_dir>/template/.git/objects
```

Consequences:
- retain pushes become thin against the template tip (slim retained.git).
- retained.git can *read* every object the template has (notably the branch
  tip) without holding a ref to it — which is what makes the read view work.
- One-directional: the template never gains a retained ref or borrows from
  retained. It stays the pristine, WIP-free mirror (see [why the template earns
  its keep](#why-keep-the-template-vs-one-unified-repo)).

### A2 — read view rooted in `retained.git`

Change the read-view builder (evolve `tip_worktree`, or add a sibling
`read_worktree` and switch curia's call site) to:

1. Resolve the branch tip via the existing `resolve_input_to_sha(&template,
   branch)` — unchanged; lands the tip's objects in the template.
2. Ensure `retained.git` exists with its alternate (A1), creating it lazily even
   when nothing has been retained yet (so a read view is available from the
   first manager turn).
3. `git -C retained.git worktree add --detach <read_path> <tip-sha>` — and on a
   later turn, hard-reset the existing worktree to the new tip (as today).

The worktree's ODB = retained.git's own objects (every artifact + merged sha) +
the template's objects via the alternate (the tip and whatever the resolver has
landed). curia's `ResolveRepoReadPathsActivity` is unchanged if we evolve
`tip_worktree` in place.

### A3 — durable merged-sha ledger (`record_merged`)

Add a clone-pool primitive:

```rust
/// Record `sha` as a durably-merged commit in this pool, under
/// `refs/retained/merged/<sha>`. The object must already be present in
/// the retain repo (it is: a merge always pushes from retained.git).
/// Idempotent; never dropped by drop_retained(namespace). Operator GC only.
pub fn record_merged(&self, sha: &Sha) -> Result<(), CloneError>;
```

Implementation: assert `has_commit(retained.git, sha)`, then
`git -C retained.git update-ref refs/retained/merged/<sha> <sha>`. No object
movement — at merge time the sha is always already in retained.git (FF: the
artifact under `pr-{n}`; rebase: sha-Y under `merge-autorebase`). The ledger ref
lives in a namespace `drop_retained(<job-ns>)` does not touch, so it survives
teardown.

curia calls `record_merged(merged_sha)` immediately after a `PushOutcome::Pushed`
(`mod.rs:673-698`), for both the FF and the auto-rebase branches. This also lets
us stop leaking the `merge-autorebase` namespace: the rebase sha is now anchored
by its ledger ref, so `merge-autorebase` can be dropped at teardown like any
other job namespace.

Optionally record the branch too (`refs/retained/merged/<branch>/<sha>`) for
listing "what landed on branch X"; the flat `<sha>` form is sufficient for
read-by-sha and is what the read view needs.

### A4 — `gc.auto = 0` on the template (correctness requirement)

Once retained.git (and working clones, per the audit's R1) borrow the template's
objects via alternates, a template GC could prune an object a borrower still
references. Set `git config gc.auto 0` on the template at init. Retain-repo and
clone GC remain operator-driven and must run only when no clone is outstanding
(the audit's R7 / "repack when idle").

### clone-pool API surface (Design A)

- `record_merged(&self, sha: &Sha) -> Result<(), CloneError>` — new (A3).
- `tip_worktree` / new `read_worktree` — read view rooted in retained.git (A2).
- `retain_commits` init path — write alternates + `gc.auto=0` (A1, A4).
- No change to `allocate`, `release`, `push_retained_to_upstream`,
  `preflight_push_retained`, `materialize_allocation`, `clone_local`,
  `resolve_input_to_sha`.

### curia consumer changes (Design A)

- `merge/mod.rs` — after a successful push (FF and rebase), call
  `pool.record_merged(&merged_sha)`; drop the never-cleaned `merge-autorebase`
  refs at teardown now that the ledger anchors sha-Y.
- `ResolveRepoReadPathsActivity` — no change if `tip_worktree` is evolved in
  place; otherwise switch the call to `read_worktree`.
- Optional: a manager-prompt note that the read path resolves any merged sha,
  not just the tip.

## Design B — considered alternative: one unified bare pool repo

This is the storage audit's **U2/U3**, and it is the direct form of the question
"if retained provides the read view, do we even need the template?" Replace
`template/` (non-bare, shallow) + `retained.git/` (bare) with a **single bare
pool repo** that holds `origin`, the branch tracking ref(s), *and*
`refs/retained/**`. Working clones spawn from it with `git clone --shared`; the
read view is a worktree off it; `record_merged` writes a ref in it. One ODB, no
alternate indirection.

### Why two object stores exist today (it was never a decision)

Worth stating plainly, because it frames the whole A-vs-B choice: the two
*object stores* are an accident, not a design goal.

- **`retained.git` was added later, as a self-contained feature.** The
  template-based pool came first (`526d09e` "extract clone-pool library and
  CLI" → `b893a5b` "umbrella per-repo layout"; docs 2026-04-14 / 05-15).
  ~A month later `retain_commits` was added in one commit (`b2ad8d5`) to solve a
  new problem — WIP must survive `release` — implemented as its own bare repo
  (doc 2026-05-17).
- **The separate *repo* was deliberate** (`retained-objects.md`): mirror purity,
  no WIP-ref leak into clones, GC isolation.
- **The separate *object store* was just the default.** `retain_commits` does a
  plain `git init --bare` (`lib.rs:2371`) with no `alternates` and no `--shared`
  anywhere in the crate (verified) — a fresh bare init is an isolated ODB by
  definition. The only stated reason touching ODB-sharing (GC isolation) is weak,
  and the storage audit recommends trading it away (R5b), having measured the
  result as waste ("zero sharing, different inodes"; `retained.git` backfilling
  the whole history).

The separation that was *intended* lives at the repo/ref level, not the
object-store level. Because the two-ODB split is accidental rather than
load-bearing, every design here reconnects the stores — A via an alternate (one
*logical* ODB), B by merging (one *physical* ODB). There is no original ODB-split
intent to preserve.

### Why keep the template (vs. one unified repo)

The template is not just storage — but the case for keeping it is weaker than
`2026-05-17-retained-objects.md` implies. Two reasons survive scrutiny; one does
not.

1. **(Debunked) "A WIP-ref-free clone source."** The original split's reason #2
   was that cloning from a repo that holds `refs/retained/**` "would also pull
   retained refs in by default unless we filter, leaking job WIP into every
   newly-allocated slot." **This is empirically false for the clone modes
   clone-pool uses.** A plain `git clone` (and `--local`, `--shared`,
   `--depth 1`, `--single-branch`) copies the default refspec
   `+refs/heads/*:refs/remotes/origin/*` only — it copies **zero** retained refs
   from a source that has them; only `git clone --mirror` (refspec `+refs/*:*`)
   does. `clone_local` (`lib.rs:754`) is a plain local clone, so a **unified
   Design-B repo would not leak retained refs into working clones either.** The
   only residual is that a *local* clone hardlinks the source's WIP *objects* in
   (unreferenced, GC-eligible, invisible to `git branch`/`log` — cosmetic, not a
   visibility leak). Note: a real ref-leak does exist today, but it is the
   explicit wildcard `+refs/retained/*:refs/retained/*` fetch in
   `materialize_allocation`'s retain-hit path (tracked as C6 in the review
   findings), present regardless of template-vs-unified. So leak-safety is *not*
   a genuine advantage of the split.

2. **A small, bounded, GC-stable clone source (the strongest surviving
   reason).** `clone_local` is a plain local `git clone`, and git's local-clone
   optimization **hardlinks the source's *entire* object directory**, not just
   the objects reachable from the cloned ref (verified: cloning a small template
   pulled 3 objects; cloning a `pool.git` holding a 200-commit archive pulled all
   603, though HEAD needs 1). Under A the clone source is the *template* —
   deliberately small and WIP-free; the growing archive lives in the *separate*
   `retained.git`, which clones never copy from (they fetch specific retain shas
   on demand). So clone cost stays bounded no matter how large the archive grows,
   and clones are **self-contained** (a hardlink survives source GC/deletion).
   Under B the clone source *is* the unbounded everything-store, so a plain
   hardlink clone drags the whole growing ledger into every ephemeral working
   clone (and hardlinks degrade to full copies on the next repack). That is what
   *pushes* B to `git clone --shared` (copy nothing, borrow) — which is exactly
   the live `pool.git`-dependency the panel flagged (a `--shared` clone loses a
   borrowed object the moment `pool.git` GCs it; verified). B is not forced to
   `--shared`, but its only alternatives are worse-or-equal: plain hardlink
   (independent, but bloats/degrades with the archive) or reachable-limited
   `file://` clones (small + independent, but slower per clone *and* gives back
   the retain-hit-path collapse). A gets cheap *and* independent clones for free
   precisely because it keeps "the thing clones copy from" decoupled from "the
   growing archive."

3. **An untouched resolve/anchor/allocate surface.** `resolve_input_to_sha`,
   the anchor (template HEAD at first allocate), and the whole allocate/release
   machinery operate against the template today. Design A changes none of them;
   Design B rewrites `template_dir`/`retain_repo_path`/`ensure_branch`/
   `shallow_clone`/the anchor and re-tests all of it — scope and risk.

4. **GC blast-radius separation.** Resolver fetch-churn and retain-archive
   churn stay in different repos, so one can be pruned without repacking the
   other's tip objects that live clones hardlink. Minor.

### The honest counter

Design B is a legitimately *simpler end-state* — the audit explicitly points at
it ("Going bare for the template saves 2.6 MB... then U2 falls out naturally").
And note that Design A's alternate makes retained.git *depend on* the template's
objects to serve the read view, so the two repos are already one **logical** ODB;
B just makes them one **physical** ODB. With reason #1 above debunked, the case
for A over B is now purely scope, risk, and migration — not correctness or
leak-safety:

- A is additive (an alternates file, a read-worktree root, one `update-ref`) and
  reversible; B is a layout change requiring a **migration of the live pool** at
  `~/.council-skookum/pools/` (existing `template/` + `retained.git/`).
- A captures most of B's storage win already (thin-pack dedup via the alternate,
  validated above), so B's marginal benefit is mostly the deleted 2.6 MB
  template working tree (the audit's U3) — which is orthogonal and can be taken
  separately (make the template bare) without committing to a full merge.
- Everything A builds (`record_merged`, the retained-rooted read view, the
  alternate) is a strict subset of what B needs, so A is a stepping stone toward
  B, not a detour.

### Independent A-vs-B verdict (merits, ignoring migration)

A 3-lens panel (correctness, long-term maintenance, conceptual simplicity), run
*separately* from the gap audit, evaluated A vs B on the merits with migration
excluded. **Unanimous: B** (correctness med-high; maintenance ~80%; simplicity
~80%).

- **Convergent reason:** G6 (shallow-graft) and G8 (borrowed-tip GC anchor) are
  the *only* A-unique gaps, and both are pure artifacts of borrowing the
  read-view tip across an alternate — they vanish under B by construction.
  G1–G5/G7/G9/G10 are layout-independent, so B's operational invariant set is a
  strict **subset** of A's, and B gets U3 (bare template, −2.6 MB) for free.
- **Convergent caveat (all three raised it unprompted):** B concentrates blast
  radius. Today's plain hardlink clones are independent of the source; B's
  `--shared` clones reintroduce a live alternate dependency on `pool.git` for
  every clone, and durable (ledger) + disposable (cache) state share one ODB.
  Mitigated by `gc.auto=0` + idle-gate (which A's alternate also needs), and B
  can fall back to hardlink (non-`--shared`) clones at the cost of some
  special-case collapse. The caveat flipped none of the three verdicts.
- **Why clones, not worktrees (it's fundamental, not a preference).** A worktree
  has **no private object store** — its `.git` is a file pointing into the main
  repo and its store *is* the main repo's `objects/` (verified). So a worktree
  cannot both work and isolate: with a writable shared store the agent's commit
  lands *in* the shared repo (no isolation, verified); with a read-only shared
  store the agent can't even `git add` (verified: `fatal: adding files failed`).
  Sandboxing a worktree doesn't isolate it — it breaks it. Write isolation
  requires a *private writable object store*, which only a clone has. (The only
  way to isolate a worktree is an fs copy-on-write overlay diverting its writes
  to a private layer — i.e. emulating a clone, with more parts.) Corollary: the
  manager **read view** correctly *is* a worktree (`tip_worktree`) precisely
  because it is read-only and needs no private store; clones are for the
  writable agent sandboxes. A `--shared` clone is the sweet spot — a worktree's
  read-sharing with a clone's private writes.
- **Isolation note (untrusted-agent threat model).** *[Superseded — this `--shared`-era
  analysis is kept for history; the current, right-sized statement is "Settled
  design → Agent isolation & threat model", which scopes the threat to accidental
  modification and rejects `--shared`.]* Given the above, the
  clones-not-worktrees choice is **write isolation**, and alternates do **not**
  defeat it — they change only object *reads* (a one-directional read-only
  borrow), never *writes*. Verified against one `pool.git`: a
  **worktree** commit landed *in* the shared repo (objects 3→6, commit present),
  while a **`--shared` clone** commit did *not* (absent from the pool; pool refs
  unchanged even after the sandbox ran `gc --prune=now` + `repack -ad`). So a
  `--shared` clone keeps the write-isolation property a plain clone has.
  - **The alternate is not a sandbox-escape vector.** It records `pool.git`'s
    absolute object path, but a path is inert: whether an agent can *write* the
    pool is set by the sandbox's filesystem permissions, not by knowing the
    string. A sound sandbox makes the path unreachable; an unsound one already
    exposed the (well-known-location) shared store. The earlier draft overstated
    this as an out-of-band write vector — it is not.
  - **The real cost is a read-*exposure* requirement, not a write risk.** For a
    `--shared` clone to function, the sandbox **must** grant the agent *read*
    access to `pool.git/objects` (the clone reads through at runtime; prune the
    borrowed object and the clone breaks). So B *forces* the shared
    everything-store to be mounted **read-only** into every agent sandbox — safe
    if read-only, but it removes the strongest posture ("don't expose the shared
    store at all") and makes a misconfigured read-write mount the thing to guard.
    A's plain hardlink/standalone clones are self-contained — they need **zero**
    runtime access to any shared store, so the sandbox can simply omit it. That
    is a real, if modest, isolation advantage for A under untrusted agents.

### Recommendation

**On the merits, B is cleaner on invariants** — and the two-object-store split it
removes was never an intentional design goal (see "Why two object stores exist
today"). A retains **two** real advantages: (1) **migration risk** — it needs no
live-pool migration, and everything it builds (`record_merged`, the read-view
contract, the namespace + ledger + anchoring fixes) carries into B unchanged; and
(2) **a small, bounded, GC-stable clone source** — by keeping the growing archive
out of the clone source, A gets cheap *and* independent working clones for free,
whereas B must pay for clone economics one of three ways (`--shared` live
dependency / hardlink bloat / slower reachable clones) — see "Why keep the
template" reason #2. So the panel's "B better" verdict holds on invariant surface
but is *not* free of cost.

So the decision reduces to **migration appetite**:

- If **Path 1 (drain + recreate)** is acceptable — and it is, because the ledger
  is net-new so nothing durable is lost — **go straight to B.** It's the cleaner
  end-state the panel and the accidental-split history both point to.
- If a drain is not acceptable (long-lived in-flight jobs you can't pause),
  land **A as a reversible stepping stone**, then transform to B in-place
  (Path 2) later.

Either way, **C0/G1 (namespace qualification) and the curia-side fixes
(G2–G5, G10) are layout-independent and should land first**, since they fix a
live correctness bug regardless of which layout wins.

### Migrating to Design B

The pool is fundamentally a **rebuildable cache** of the dev bare: the template
is just a shallow clone, and recycled slots/allocation records are reconstructable.
The *only* non-reproducible state is (a) retained refs for jobs that are mid-flight
(yielded under AskManager, whose artifact lives only in `retained.git`), and
(b) — once this work ships — the `refs/retained/merged/*` ledger. That framing
makes the migration tractable: preserve those refs, treat everything else as
disposable.

**Target layout.** Collapse `template/` + `retained.git/` into one bare repo,
`<repo_dir>/pool.git/`, that carries:
- `origin` → the dev bare (same URL the template uses today);
- the branch tip as `refs/remotes/origin/<branch>` (kept "present but not
  current" exactly as the template does now — objects land, `refs/heads/*` is
  never advanced);
- `refs/retained/<ns>/<sha>` and `refs/retained/merged/<sha>` (the archive +
  ledger);
- `gc.auto = 0`.
Working clones spawn via `git clone --shared <pool.git> <dest>` (alternates →
`pool.git/objects`); the read view is a `worktree add --detach` off `pool.git`;
`record_merged` / `retain_commits` / `push_retained_to_upstream` all target it.
`anchor` and `clones/` / `allocated/` / `lock` are unchanged on disk.

**Code: dual-layout detection (avoids a flag day).** Make the `RepoPool` path
helpers probe layout once: if `<repo_dir>/pool.git/` exists, use the unified
repo; else fall back to today's `template/` + `retained.git/`. New pools are
created unified; existing pools keep working untouched until recreated or
transformed. The legacy branch can be deleted a release later, once no
two-repo pools remain. This is the same idempotent-upgrade pattern A1/A4 already
use (write alternate + `gc.auto=0` on next touch).

**Path 1 — clean cut (recommended for the live pool).** Because the ledger is
*net-new* in this work, the first adoption of B has nothing historical to carry,
so the simplest correct migration is drain-and-recreate:
1. Quiesce the pool: stop dispatching new jobs; let outstanding jobs reach a
   teardown point so `allocated/` drains and no job is mid-yield (no live
   `refs/retained/<pr-n>/*` still needed). For a dev pool this is usually
   "finish or abandon in-flight PRs."
2. Delete the pool repo dir(s) for each `<name>` (or the whole `<pool>/`).
3. Let the next `add` / `ensure_branch` / `allocate` rebuild in the unified
   layout — a fresh shallow fetch from origin. No data loss because nothing
   durable remained after step 1.

This is viable precisely because there is no merged-ledger to preserve *yet*; it
is the right call when B is adopted at the same time as (or instead of) A.

**Path 2 — in-place transform (zero-downtime / preserve in-flight + ledger).**
Once a ledger exists, or to migrate without draining, transform under the pool +
retain locks:
1. Acquire `lock` and `retained.lock`; snapshot `allocated/`.
2. Build `pool.git` so the branch tip lands in the **right ref namespace**. A
   naive `git clone --bare template pool.git` is wrong: it maps `refs/heads/*`
   → `refs/heads/*` and **drops `refs/remotes/origin/*`** (verified), but the
   pool tracks the branch as `refs/remotes/origin/<branch>`. Instead:
   `git init --bare pool.git`, set `origin` = the template's origin URL (the dev
   bare), then `git -C pool.git fetch origin` to land `refs/remotes/origin/*`
   (the branch tip + its objects). Set `gc.auto = 0`. Confirm the `anchor` sha
   is reachable.
3. Import the archive + ledger:
   `git -C pool.git fetch <repo_dir>/retained.git '+refs/retained/*:refs/retained/*'`
   — brings every `refs/retained/**` ref *and* its objects across. (This is the
   one place we *want* the wildcard refspec.)
4. Verify: every ref present in `retained.git` resolves in `pool.git`
   (`for-each-ref` diff + `cat-file -e` each target); `origin` URL matches; the
   branch tip and `anchor` sha are present.
5. Flip layout (the path helpers now resolve `pool.git/`), then **repoint the
   slots**. Outstanding clones and recycled slots in `clones/` were plain local
   clones whose `origin` points at the old `template/` path — verified to
   *dangle* once the template is deleted. They can still be **released** (release
   needs only `anchor` + `clones/`, no fetch), but any slot that will be
   **reused** — or any `reuse_at`/`fetch_from_template`/`prepare_clone` fetch —
   needs `origin` remapped to `pool.git`. Either sweep `git remote set-url
   origin <pool.git>` over `clones/*` and live allocations, or `clean` the
   recycled slots after the flip and let them rebuild as `--shared` off
   `pool.git`. New clones are `--shared` from the start.
6. Remove `template/` and `retained.git/` after step 4 verifies. Their objects
   are either copied into `pool.git` or still hardlinked-alive in outstanding
   clones — deleting one hardlink name preserves the inode (verified: a clone
   reads its tip fine after the template is `rm -rf`'d) — so removal is safe.

**Preserved vs lost.** Path 2 preserves all retained refs (archive + ledger),
outstanding allocations, the anchor, and recycled slots. Path 1 preserves
nothing but is only chosen when nothing durable remains. Neither loses upstream
data — the dev bare is untouched throughout.

**Rollback.** Path 1 is its own rollback (recreate the old layout by reverting
the code). For Path 2, keep `template/` + `retained.git/` until verification
passes and the first post-migration merge round succeeds; if anything is wrong,
delete `pool.git/` and the dual-layout probe falls back to the originals.

**Orthogonal pre-step.** The audit's U3 (make the *template* bare — it saves
2.6 MB and nothing reads its working tree) can land independently before B,
shrinking the eventual transform to "merge two bare repos."

## Confirmed gaps & required fixes (G1–G10)

16 findings survived adversarial re-verification (11 high, 5 medium); 4 were
dismissed. Grouped into 10 fixes. **G1 is a pre-existing bug to land
regardless**; G3–G10 are required revisions to Design A; G2/G5 are A-interactions.

- **G1 — namespace collision in the shared `retained.git` [HIGH; pre-existing,
  independent of A].** `pr-{pr_n}` (and the `merge-autorebase` constant) are not
  unique within the per-repo `retained.git`; `drop_retained("pr-{n}")` deletes
  the whole prefix → clobbers a sibling/cross-project job's in-flight artifact,
  including a **live AskManager yield's only copy**. Violates INV-2/INV-3/INV-1.
  **Fix:** qualify *every* retain/drop namespace with a repo-scope-unique
  discriminator derived from the globally-unique `node_base` (project_name alone
  is insufficient — `sub_node_dir` warns `(project, child_id)` collides across
  the tree) + `pr_n`, using the **identical** string at retain and drop sites; or
  content-address WIP refs (`refs/retained/wip/<sha>`) so drop is per-sha. Add a
  test: two pools sharing one `retained.git`, both `pr_n=5`, one mid-yield —
  assert the other's teardown doesn't delete the live ref.
  - **Ref vs object / why it's latent today.** `drop_retained_refs` runs
    `update-ref -d` only (`lib.rs:2510`); the commit *object* stays, and the
    crate runs **no GC anywhere** (verified). `has_commit` checks object
    presence (`cat-file -e`, `lib.rs:588`), not the ref — so after a
    cross-project drop the victim's allocate/preflight/push *still resolve the
    dangling sha*. The collision is therefore **masked** until a `git gc` prunes
    the unreferenced object — which is precisely what this work introduces (GC
    discipline under alternates) and what B's `--shared` clones worsen (a live
    borrow loses the object on pool GC; verified). Adding GC *unmasks* a
    corruption bug currently hidden behind "we never GC."
  - **No branch fallback for the victims.** Retained commits live only under
    `refs/retained/<ns>/<sha>`, never `refs/heads/*`, so the retain ref is the
    sole anchor. Already-*merged* shas are safe (the dev bare's `refs/heads/*`
    references them independently); the vulnerable ones are un-merged
    artifacts / yields / topic-branch intermediates with no origin copy.
  - **The existing test gives false confidence:**
    `drop_retained_refs_removes_namespace_refs` (`lib.rs:6390`) drops `pr-1` and
    checks a *different* namespace (`pr-2`) for the *same* sha survives — it never
    exercises two jobs colliding on the *same* namespace for *different* shas.
- **G2 — don't teardown-drop the `merge-autorebase` constant [HIGH; A makes it
  worse].** It's a shared subtree; A's proposed drop turns a benign leak into
  cross-job deletion. **Fix:** make the rebase retain key job-unique and drop it
  only at the producing job's own teardown; `record_merged` the rebase sha
  *before* it becomes droppable. Minimal: just don't add the teardown-drop.
- **G3 — `record_merged` must not hinge on the transient `Pushed` arm [HIGH].** A
  kedge crash/replay between push-lands and ledger-write re-enters as
  `AlreadyAtTip` → ledger never written. **Fix:** also `record_merged` on
  `AlreadyAtTip` when the tip is this job's own head (idempotent, so harmless);
  better, lift the ledger write to the **MergeService boundary**
  (`MergeOutcome::Merged`) and drive it off the actual post-push origin tip, so
  it covers every backend and survives replay.
- **G4 — GitHub-backed merge sha isn't in `retained.git` [HIGH].** It's
  GitHub-created, so `record_merged`'s `has_commit` precondition fails. **Fix:**
  fetch the merged base oid into `retained.git` (sha-direct, the lock-free
  `resolve_input_to_sha` pattern) *then* record — or give `record_merged` a
  fetch-if-absent variant. Until then, the read view must treat such shas as
  not-held and fail loudly (G10), not emit `bad object`.
- **G5 — anchor a borrowed base by its *dependent*, not its producer [HIGH].** An
  un-merged topic-branch intermediate a stacked sibling builds on is anchored
  only by the producer's `pr-{n}` (dropped at producer teardown) and is never
  ledgered (not merged) → unre-allocatable once the producer ends. **Fix:** when
  a job is dispatched on a retain-resolved base, it writes its *own* job-scoped
  retain ref on that sha *before* the validate→allocate window (new
  `retain_borrowed(ns, sha)`, or `allocate` takes an owning namespace and creates
  the ref on the retain-hit path). Refcount by dependents. (`record_merged` is
  the *merged* ledger and correctly does not cover this.)
- **G6 — read view needs a synthesized shallow graft [HIGH; corrects the
  Mechanism claim].** `alternates` don't carry the lender's `shallow` file, so
  `git show <tip>` hard-errors on the absent parent. **Fix (verified):** write
  the resolved tip into `retained.git/shallow` (unioned with the template's
  `shallow`) before `worktree add`. Tests must assert `git show`/`git log`
  *succeed*.
- **G7 — decouple the read view from a live branch tip [HIGH].** A2 resolves the
  tip *first* and roots the worktree there; if a topic branch is merged+deleted
  on origin, `resolve_input_to_sha` fails → `tip_worktree` returns `Err` → the
  manager can read **none** of the durably-ledgered shas it still holds. **Fix:**
  materialize the retained-rooted worktree unconditionally; treat tip-resolve
  failure as non-fatal (fall back to a stored last-known-tip ref / a ledger tip),
  emit a loud stale-tip warning. By-sha ledger reads then work regardless of
  branch existence — which is the actual "any branch, no advance knowledge"
  contract.
- **G8 — anchor the borrowed tip in the *lending* repo [HIGH].** The read view
  isn't allocation-tracked and the tip is unreferenced in the template, so
  template GC can prune it (INV-7). **Fix:** at read-view build, under the pool
  lock, write `refs/pool/readtip/<branch> = <tip>` in the **template** (restores
  the GC-root protection today's linked-worktree HEAD provides). `gc.auto=0`
  (A4) is defense-in-depth; the idle gate must count read-view worktrees as
  borrowers.
- **G9 — per-reader, collision-free read-view worktree path [HIGH].** Concurrent
  managers from different projects race a hard-reset on the same branch-keyed
  worktree, and lossy branch-name sanitization (`lib.rs:104`) can serve the wrong
  tree. **Fix:** key the worktree path on `project+instance+collision-free
  branch digest`; never `reset --hard` a worktree a live reader holds
  (refcount/lease under the pool lock).
- **G10 — loud per-sha reachability gate [MEDIUM; INV-5].** An unheld sha yields
  raw `fatal: bad object`, misread as lost work. **Fix:** the manager-prompt
  contract enumerates exactly which sha classes resolve (current tip + every
  `refs/retained/merged/<sha>` + live retained artifacts); a miss = "NOT durably
  held by pool" = permanent/non-retryable. Provide a guarded probe (`cat-file -e`
  wrapper) or a typed `Held/NotHeld` helper mirroring
  `dispatch_invariant::assert_shas_reachable`. This also covers the
  abandoned/cancelled post-mortem case (either anchor those artifacts too, or
  fail loud by design).

**Net:** the audit *validated the approach* and converted "looks done" into a
checkable list. The sha-keyed ledger is sound; the read-view-over-retained
mechanism works *with* G6; and the dominant risk — G1 — is independent of this
feature and worth fixing on its own.

## Lifecycle & GC

- **Ledger durability.** `refs/retained/merged/<sha>` is written on merge and
  **never auto-dropped**. It is the write-through record; a manager must be able
  to read a sha long after the job that produced it is gone.
- **Growth.** Each merge adds one ref (and, via the alternate, only the
  merge-commit's unique objects). Over a long-lived pool this accumulates, like
  any archive. Reclamation is the operator's existing `git gc` story:
  `git -C <repo>/retained.git gc --prune=now` against a quiescent pool. With
  `gc.auto=0` on the template (A4), GC must run only when no clone is
  outstanding (audit R7). No new auto-pruning is introduced (per the chosen
  durable-forever policy).
- **Job namespaces** (`pr-{n}`, and now `merge-autorebase`) are still dropped at
  teardown; only the `merged/` ledger persists.

## Concurrency

`record_merged` is a local `update-ref` on retained.git. It mutates ref state, so
it takes the **retain lock** (`PoolLock::acquire_retain`, `lib.rs:2368`) like
`retain_commits`/`drop_retained` — never held across network I/O. The read-view
build already takes the pool lock (`tip_worktree`, `lib.rs:1123`); rooting it in
retained.git keeps that. The alternate is read-only borrowing and needs no
locking. Writing the alternates file at retain-init happens under the retain lock
that already guards first-use creation (closing the same double-`init --bare`
race the doc already documents).

## Migration / back-compat

- **Existing pools** (`template/` present, `retained.git/` maybe present) keep
  working: A1 writes the alternate idempotently on the next `retain_commits` (or
  read-view build), upgrading old retain repos in place — mirroring how
  `receive.shallowUpdate` is already set every call (`lib.rs:2399-2409`).
- **Read view before any retain** — A2 lazily creates `retained.git` + alternate
  even with zero retained refs, so the read view is available from turn one.
- **No on-disk layout change** — paths, slot ids, allocation records all
  unchanged. (Design B, by contrast, would require a migration.)
- **CLI** — `clone-pool` gains nothing required; a `record-merged <pool> <name>
  <sha>` subcommand is optional for parity/testing.

## Risks & open questions

- **R1 — cross-repo GC corruption.** The alternate means a careless template GC
  can orphan borrowed objects. Mitigated by A4 (`gc.auto=0`) + idle-only GC.
  This risk already exists for `--shared` clones (audit R1); A4 is the same
  discipline.
- **R2 — pool relocation breaks absolute alternates** (audit Q2). The alternates
  path is absolute; moving the pool root on disk breaks retained.git's view just
  as it already breaks `--shared` clones. Acceptable; document it.
- **R3 — worktree from a bare repo with a *shallow* alternate.** The template is
  shallow, so `git log`/ancestry beyond depth-1 in the read view is unavailable;
  `git show <sha>` of any *individual* present sha works (validated). The read
  view is for inspecting specific shas, not walking deep history — acceptable and
  matches the contract. Verify behavior of `git worktree add` when the requested
  tip is reachable only via the alternate (validated in sandbox; add a test).
- **R4 — ledger unbounded growth.** Accepted by the durable-forever decision;
  reclaimed by operator GC. Revisit only if a pool's `merged/` ref count becomes
  an operational problem.
- **Q — record at clone-pool or curia level?** Proposed: the *primitive* lives in
  clone-pool (`record_merged`), the *policy* (call it on every successful merge)
  lives in curia, next to the push. Keeps clone-pool mechanism-only.

## Test plan

clone-pool (in `src/lib.rs` test module, matching existing conventions):
- `retained_git_gets_alternate_to_template_on_init` — alternate file written,
  absolute, points at template objects.
- `retain_push_is_thin_against_template_alternate` — pushing a tip-child lands
  only the unique objects (assert object-count delta, not full backfill).
- `read_worktree_shows_tip_and_arbitrary_retained_sha` — worktree off
  retained.git can `cat-file`/`show` both the tip (via alternate) and a retained
  sha on no branch.
- `read_worktree_available_before_any_retain` — lazily creates retained.git +
  alternate.
- `record_merged_writes_durable_ref_and_is_idempotent`.
- `record_merged_survives_drop_retained_of_job_namespace`.
- `record_merged_errors_when_sha_absent_from_retain_repo`.
- `template_has_gc_auto_zero_after_init`.

curia:
- merge service calls `record_merged` on FF and on auto-rebase success; verify
  the merged sha is readable from a freshly-built read view.
- teardown drops `merge-autorebase` now that the ledger anchors sha-Y; verify the
  sha is still readable via the `merged/` ledger after teardown.

## Source pointers

- Read view today: `clone-pool/src/lib.rs:1112` (`tip_worktree`),
  `:3316` (public).
- Retain machinery: `:2352` (`retain_commits`), `:2476` (`drop_retained_refs`),
  `:1702` (`materialize_allocation`).
- Merge flow: `curia/src/services/merge/mod.rs:569` (`merge`),
  `:786` (`auto_rebase_and_push`), `:1167` (`auto_rebase_onto`),
  `:1210` (rebase retain), `:895` (`push_blocking`).
- Read-path delivery: `curia/src/workflows/pr/activities.rs:1071`
  (`ResolveRepoReadPathsActivity`), `curia/src/workflows/pr/types.rs:86`
  (`RepoReadPath`).
- Teardown drop: `curia/src/workflows/pr/scope_kinds/pr_job.rs:1916`.
