# clone-pool — agent instructions

clone-pool is a Rust library and CLI for managing pools of reusable local
git clones: allocate a working copy at a commit, work in it, release it
back for recycling, with retained-commit survival across releases and
push-to-upstream primitives.

## Design invariants

- Callers never need to run git themselves. The public API must work
  without manual git surgery around it; when an internal git detail leaks
  (e.g. a shallow source clone lacking history a caller needs), fix it
  inside the library rather than documenting a git workaround for
  callers.

## Doc map

- `README.md` — orientation: what the pool is, CLI commands, the library
  surface, caveats.
- `docs/design.md` — the design and architecture: the mirror and how
  objects enter it, clones, retention and the merge ledger, bound
  upstreams, concurrency, garbage collection, errors. It describes the
  code as it is and changes with it.
- `plugin/README.md` — how the agent plugin works.
- API detail: rustdoc in `src/`.

## Documentation process

Documentation follows **progressive disclosure**: each level of the tree
answers "what is this, and where do I look next?" at its own altitude, and
each fact lives at the deepest level that owns it.

### The README ladder

- The root `README.md` orients a newcomer: what the project is, the core
  concepts, how to build and test it, and a map of the major directories
  and docs with a one-line summary each. It links downward; it does not
  carry subsystem detail.
- A directory gets its own `README.md` once its purpose or internal
  structure stops being obvious from the parent's one-liner. A directory
  README covers what lives there, how the parts relate, the invariants a
  change must preserve, and links to the docs that own the deeper
  rationale. Trivial directories don't need one.
- Module and API detail lives in rustdoc (`//!` module headers and item
  docs). READMEs point at modules; they do not restate API contracts.
- Each fact has exactly one home. A parent summarizes in one line and
  links; it never restates a child's detail. When a topic outgrows its
  level — more than a screenful in one README section — push the detail
  down (child README, design doc, or rustdoc) and keep a link.

### Read before you change

Before editing code, read the README chain that covers the files you are
touching: the root `README.md`, the `README.md` of each directory on the
path down to your files, and the docs they link for the behavior you are
changing. Read the path, not the whole tree — that is what the ladder is
for.

### Update as part of the change

Docs ship in the same commit as the code they describe, never as a
follow-up:

- If your change makes any statement in a README, design doc, or rustdoc
  false or incomplete, fix that doc as part of the change.
- Before you finish, re-read the READMEs you read on the way in: do they
  still describe the code as it now is?
- A new directory or subsystem gets a one-line entry in its parent's
  README, and its own README once it crosses the threshold above.
- When you rename or remove something, grep the docs for references to
  it.
- If you find docs that were already wrong before your change, fix them
  in place when the fix is small and you are sure of the facts; otherwise
  call out the staleness in your summary.
- Docs that don't yet match the ladder converge opportunistically: when
  your change touches a section that sits at the wrong level, move it to
  its home rather than growing it in place.

### Style

- Describe what the code does **now**. Never narrate history — no
  "previously", "no longer", "used to", "instead of the old". Git history
  holds the past. When explaining *why*, state the current rationale or
  invariant, not a contrast with what came before.
- No internal task numbers ("#212") and no bare commit SHAs in docs or
  comments.
- Link instead of restating: if a fact is already written down somewhere,
  cite its home.
