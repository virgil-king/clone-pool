# clone-pool — Session Ownership & Agent Plugin — Design (v2)

Date: 2026-09-13
Status: approved; plugin ownership model and Codex scope revised by
`2026-09-24-per-agent-ownership-and-codex.md`

## Summary

`clone-pool` today has no concept of *who* holds an allocated clone. This
adds a durable session-ownership registry to the crate, and a Claude Code
plugin (skill + hooks) that teaches an agent to acquire a pooled clone to
work in, and enforces — via a `Stop` hook — that the agent commits (or
discards) its changes and releases the clone before the agent's turn ends.

This supersedes the `session-ownership-plugin` branch/design
(`docs/2026-09-12-session-ownership-plugin-design.md` on that branch),
which was built against a stale local checkout of this repo (80 commits
behind real `origin/main`) and targeted a free-function API
(`allocate`/`release`/`clones_dir`) that no longer exists. That branch is
superseded and not merged; this document targets the current
`Pool`/`RepoPool`/`AllocatedClone` handle-type API.

The plugin is built once against the Claude Code plugin/hook spec. The
ChatGPT Codex app already installed on this machine loads that same spec
verbatim (confirmed: the `kbtz-tools` and `vecmem` plugins run there
unmodified, including the exact `SessionStart` → `$CLAUDE_ENV_FILE`
session-id pattern this design reuses), so no parallel implementation is
built for it. The standalone open-source Codex CLI (AGENTS.md/MCP only,
no hook system) is explicitly out of scope.

## Goals

- Let an agent acquire a pooled clone, associate it with its own Claude
  Code session, and have that association survive process restarts
  (durable, not in-memory) — each CLI invocation (`acquire`, `release`,
  `sessions`) is its own short-lived process.
- Block the agent from ending its current turn while it still holds an
  unreleased clone, giving it the chance to commit/discard and release —
  never force-acting on the agent's behalf.
- Reuse the crate's existing `flock`-based locking primitive
  (`PoolLock`) rather than inventing a second, unlocked state store.
- Ship a skill that teaches the acquire → work → commit → release
  lifecycle, including the destructive edges (release cleans untracked
  files; discard throws away tracked changes) and when *not* to use it.

## Non-goals

- Automatic cleanup of clones abandoned by a session that crashes or is
  killed before any `Stop` event fires. This is a *different* problem
  from the crate's existing `RepoPool::reclaim_orphans_in(scope)`, which
  reclaims allocations whose **owning OS process** has died — that
  mechanism is not reusable here because every CLI invocation
  (`clone-pool acquire ...`) is its own short-lived process that exits
  the moment the command returns, so a PID recorded at `acquire` time is
  already dead before the agent's session (which is not that process) has
  even started working in the clone. Registry entries whose `Stop` event
  never fires are simply orphaned until a human runs `clone-pool
  sessions`/`status`/`clean`. A future `sessions gc --max-age` could
  address this; not built now.
- Support for the standalone open-source Codex CLI.
- Cross-machine / NFS registries — same same-host-only limitation the
  crate's `flock` locking already has.
- The `Stop` hook never itself calls `release` or `discard`, and never
  falls back to force-cleanup if an agent fails to comply (including at
  Claude Code's built-in stop-hook block cap). Enforcement is entirely
  block-and-message; all destructive or state-clearing actions are the
  agent's own, deliberate tool calls.
- Modifying `RepoPool`'s existing allocation-record (`allocated/`)
  mechanism, which is process-PID-keyed and serves long-lived in-process
  library callers (e.g. an orchestrator holding an `AllocatedClone`
  handle for the duration of a workflow task). The session registry is a
  separate, additive, CLI-facing mechanism for short-lived callers keyed
  by Claude Code session id instead.

## Interaction with orchestrator-managed sessions (curia)

Some Claude Code sessions run as `curia`-orchestrated implementer agents,
whose working directory is an `AllocatedClone` acquired and released by
curia's own orchestrator process directly through the `Pool`/`RepoPool`
library API — never through this crate's CLI, and never with `--session`.
Investigation of curia's spawn path confirmed:

- Curia spawns the real `claude` CLI (not a restricted mode), and sets no
  plugin-isolation flags — the spawned session fully inherits the host
  user's `~/.claude` plugin/marketplace config. If this plugin is
  installed at the user level, its hooks genuinely execute for curia
  implementer sessions too.
- The implementer process never itself calls `clone_pool` (CLI or
  library) — curia's orchestrator does all acquire/release calls around
  the implementer's lifetime. The implementer only ever sees a working
  directory that already exists.

Given that, this plugin's `Stop` hook is harmless for a curia session **by
construction**, not by luck: it blocks only when `clone-pool sessions
<session_id> --json` returns outstanding records, and a record is only
ever created by an explicit `clone-pool acquire ... --session <id>` call.
Since the implementer never makes that call on its own, the registry for
its session id is always empty, and the hook is a guaranteed silent no-op
— structurally, regardless of whether curia's own orchestrator elsewhere
uses this same crate.

The one real risk is **skill-triggered confusion**: the skill's own
guidance ("acquire an isolated scratch clone") could read, to an
implementer already sitting inside an orchestrator-provided clone, as
applying to its own directory. The skill addresses this explicitly (see
below) — this is a documentation fix, not a mechanism fix, since the
mechanism is already safe.

## Session-ownership registry

### Storage

One JSON file per session under `$CLONE_POOL_STATE_DIR` (default
`~/.clone-pool/sessions`): `sessions/<session_id>.json`, holding a list of:

```json
{
  "pool_dir": "/tmp/mypool",
  "name": "myrepo",
  "dest": "/tmp/work",
  "commit": "3a2b1c0...",
  "acquired_at": 1757701440
}
```

(`acquired_at` is Unix seconds — no new date/time dependency needed.)

Per-session files mean unrelated sessions never contend for a lock.
Concurrent tool calls *within* one session (e.g. parallel subagents
acquiring different clones) are made safe by an exclusive `flock` on the
session's own file during read-modify-write, via a new
`PoolLock::acquire_session` variant alongside the crate's existing
`PoolLock::acquire` (pool lock) and `PoolLock::acquire_retain` (retain
lock) — same struct, same `acquire_file` primitive, a third lock type
that never nests with the other two (it locks a file under
`$CLONE_POOL_STATE_DIR`, entirely outside any pool's own directory tree).
`PoolLock` gains a `fn file(&mut self) -> &mut File` accessor (its
current `_file` field is write-only/unused outside `Drop`) so registry
code can read and rewrite the locked file's contents directly, matching
how `acquire`/`acquire_retain` already return a lock the caller then does
further I/O under.

`dest` and `clone_dir` are **canonicalized at the CLI boundary** before
being recorded or used to clear a record (falling back to
`current_dir()?.join(path)` if canonicalization fails, e.g. because the
path doesn't exist yet at record time in an edge case). This exists
because the registry's self-heal (below) checks `dest.exists()`, which
for a relative path resolves against whichever process's current
directory calls it — the CLI invocation that ran `acquire` may run from a
different directory than the one that later runs `clone-pool sessions`
(e.g. the `Stop` hook). Storing an absolute path makes that check
directory-independent. As defense in depth, the self-heal additionally
never prunes a *relative*-path record (only absolute paths that don't
resolve), so a record from a caller that doesn't canonicalize degrades to
"never self-heals" rather than "silently and permanently destroyed."

### Library API (in `src/lib.rs`, alongside the existing handle types —
this crate is intentionally single-file; no new module is introduced)

```rust
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OwnershipRecord {
    pub pool_dir: PathBuf,
    pub name: String,
    pub dest: PathBuf,
    pub commit: String,
    pub acquired_at: u64,
}

impl OwnershipRecord {
    /// Stamps `acquired_at` as the current Unix time.
    pub fn new(pool_dir: PathBuf, name: String, dest: PathBuf, commit: String) -> Self;
}

pub fn record_ownership(
    state_dir: &Path,
    session_id: &str,
    record: OwnershipRecord,
) -> Result<(), CloneError>;

pub fn clear_ownership(
    state_dir: &Path,
    session_id: &str,
    dest: &Path,
) -> Result<(), CloneError>; // no-op if absent; does not create a file
                              // if the session has none

pub fn list_ownership(
    state_dir: &Path,
    session_id: &str,
) -> Result<Vec<OwnershipRecord>, CloneError>; // returns Ok(vec![]) without
                                                // creating a file if the
                                                // session has none
```

Return type is `Result<_, CloneError>` to match the crate's existing
error convention (`impl From<io::Error> for CloneError` already exists,
so `?` composes normally). `session_id` is validated before it's used to
build a path: empty, or containing `/`, `\`, or `..`, is rejected as
`CloneError::Other(io::Error::new(InvalidInput, ...))` — real Claude Code
session ids are UUIDs, so this is hardening against a malformed or
malicious value reaching the filesystem, not a workflow anyone hits in
practice.

`list_ownership` self-heals: any record whose `dest` is an *absolute*
path that no longer exists on disk (manually deleted clone, crashed
process that never released) is pruned and the file rewritten, rather
than reported as still outstanding forever. A record with a relative
`dest` is never pruned (see canonicalization note above). Both
`record_ownership` and `clear_ownership` check whether the session's file
exists *before* taking the lock / creating anything — a pure read or a
clear-when-absent never creates a file, so a `Stop` hook querying a
session that never used clone-pool leaves no trace.

### CLI changes (`src/main.rs`)

- `acquire <pool-dir> <name> <dest> --commit <sha> [--session <id>]` —
  when `--session` is given, canonicalizes `dest` (after `allocate`
  succeeds, so it exists) and calls `record_ownership`. Omitting it
  preserves today's behavior exactly, so existing non-agent callers are
  unaffected.
- `release <clone-dir> <pool-dir> <name> [--session <id>]` — when
  `--session` is given, canonicalizes `clone_dir` **before** calling
  `release()` (afterward the directory has been renamed away into the
  pool) and calls `clear_ownership` with that canonicalized path.
  `--session` must be given symmetrically with `acquire` for the record
  to round-trip; omitting it on either call simply opts that acquisition
  out of tracking.
- New: `clone-pool sessions <session-id> [--json]` — prints outstanding
  ownership records for a session. `--json` prints a bare JSON array
  (`[]` when empty); the default text form prints one line per record,
  nothing at all when empty. Reads `$CLONE_POOL_STATE_DIR`, defaulting to
  `~/.clone-pool/sessions` (falling back to `.` if `$HOME` is unset).

Exit codes and error-message conventions match the existing CLI (`0`
success, `1` operation failure, `2` bad arguments; errors to stderr).

## Plugin

New top-level directories in the `clone-pool` repo, mirroring the layout
already used by the `vecmem` repo's bundled plugin — including its
repo-root marketplace manifest, which is what actually makes the plugin
installable via `/plugin marketplace add`:

```
clone-pool/
├── .claude-plugin/
│   └── marketplace.json
└── plugin/
    ├── .claude-plugin/
    │   └── plugin.json
    ├── hooks/
    │   └── hooks.json
    ├── scripts/
    │   ├── session-env.sh
    │   └── stop-guard.sh
    └── skills/
        └── using-clone-pool/
            └── SKILL.md
```

`.claude-plugin/marketplace.json` mirrors `vecmem`'s exact shape:
`$schema`, `name: "clone-pool"`, a description, `owner.name: "virgil"`,
and one entry in `plugins` (`name`/`description`/`version` matching
`plugin/.claude-plugin/plugin.json`, `author.name: "virgil"`, `source:
"./plugin"`).

### `hooks/hooks.json`

- `SessionStart` → `scripts/session-env.sh`
- `Stop` → `scripts/stop-guard.sh`

### `scripts/session-env.sh`

Same pattern as `kbtz-tools`' `session-env.sh`: read stdin, extract
`.session_id` via `jq`, append `export CLONE_POOL_SESSION_ID=<id>` to
`$CLAUDE_ENV_FILE` — guarded by `[ -z "${CLONE_POOL_SESSION_ID:-}" ]` so a
resumed session keeps its original id rather than overwriting it
mid-ownership. This makes `$CLONE_POOL_SESSION_ID` available to every
subsequent Bash tool call the agent makes for the rest of the session,
matching exactly the `session_id` value the `Stop` hook later receives via
its own stdin JSON.

### `scripts/stop-guard.sh`

"Stopping" here means the agent finishing its *current turn* — Claude
Code's `Stop` hook fires whenever the main agent is about to yield
control back to the user, i.e. at the end of every turn, not only when
the whole session/process is exiting. In practice this means a clone
acquired mid-conversation must be released before the agent can pause for
the next message, not only at the very end of the whole session.

Read-only and non-destructive:

1. Read stdin, extract `session_id`. Guard the `jq` parse itself
   (`2>/dev/null || exit 0`) so malformed stdin fails open silently,
   the same as a missing `session_id`.
2. If no `session_id`, or `clone-pool` isn't on `$PATH`: exit 0, no
   stderr.
3. Run `clone-pool sessions "$session_id" --json`. Any error (including
   the command itself failing) is treated the same as "no records" —
   exit 0.
4. If records remain, write a message to stderr listing each `dest` (with
   its `pool_dir`/`name`) and instructing: commit changes (`git add`
   first — release deletes untracked files) or `clone-pool discard
   <dest> <pool_dir> <name>` to abandon, then `clone-pool release <dest>
   <pool_dir> <name> --session "$session_id"`. Exit 2 to block the stop.
5. Otherwise exit 0.

The hook never calls `release`/`discard` itself. If an agent cannot
resolve the block, Claude Code's own built-in cap (8 consecutive blocks,
raisable via `CLAUDE_CODE_STOP_HOOK_BLOCK_CAP`) allows the stop anyway,
leaving the clone acquired (and possibly dirty) for a human to find via
`clone-pool status`/`sessions`. No forced cleanup happens at that point
either.

This script is harmless for a session that never calls `clone-pool
acquire --session` itself — including curia-orchestrated implementer
sessions (see "Interaction with orchestrator-managed sessions" above):
`clone-pool sessions <id>` returns `[]` for any session id with no
recorded acquisitions, so step 3 always exits 0 for them.

### `skills/using-clone-pool/SKILL.md`

Teaches the full lifecycle:

- When to reach for a pooled clone: an isolated **additional** scratch
  working copy (a build sandbox, testing changes without touching the
  real checkout, parallel agent workers) — explicitly **not** for the
  agent's own primary working directory if that directory was already
  handed to it by an external orchestrator (curia is named as the
  concrete example: a curia implementer's working directory is already
  an orchestrator-managed clone-pool allocation; re-acquiring it via this
  skill would be redundant at best and is not what the skill is for).
- Bootstrapping a pool once: `add` (template doesn't exist yet) / `ensure`
  (branch present, fetches if missing).
- Acquiring: `clone-pool acquire <pool-dir> <name> <dest> --commit <sha>
  --session "$CLONE_POOL_SESSION_ID"` — noting `$CLONE_POOL_SESSION_ID` is
  exported by the plugin's own `SessionStart` hook, not something the
  agent computes itself.
- Working in the clone; committing (including `git add` for new files)
  before releasing, since **release deletes untracked files**.
- Releasing: `clone-pool release <dest> <pool-dir> <name> --session
  "$CLONE_POOL_SESSION_ID"` — the same `--session` flag is required on
  release, symmetrically with acquire, for the ownership record to be
  cleared. `release` moves the clone's directory away regardless of
  whether `--session` is passed, so omitting it doesn't leave a
  persistent block: if the acquisition was tracked, the record simply
  goes stale and self-heals (gets pruned) the next time the session's
  registry is read, rather than blocking stop indefinitely.
- Abandoning work instead: `clone-pool discard <dest> <pool-dir> <name>`
  then `release` (same `--session` flag) — `discard`'s signature also
  takes `<pool-dir> <name>`.
- The enforcement contract: the agent's turn cannot end while it holds an
  unreleased clone — this is a hard gate, not a reminder, so release
  promptly rather than deferring it, and understand that acquiring a
  clone means committing to finishing that work (or discarding it) before
  being able to pause for the next user message.
- Multiple concurrent acquisitions (different pools/repos in one session)
  are supported; all must be released before stop is allowed.

## Testing

- Unit tests added to the crate's existing `mod tests` in `src/lib.rs`
  (this crate keeps all its tests in-file; no new test module split):
  `record_ownership`/`clear_ownership`/`list_ownership` round-trip, the
  no-op-when-absent path (including "does not create a file" for
  `clear_ownership` and `list_ownership`), the prune-on-missing-absolute-
  `dest` self-heal, the never-prune-a-relative-`dest` defense-in-depth,
  and concurrent-writer safety under the file lock (real OS threads, real
  `flock`, following the crate's existing style for testing concurrency,
  e.g. `tests/fuzz_concurrent.rs`).
- New `tests/session_ownership_cli.rs` integration test exercising the
  built CLI binary (`env!("CARGO_BIN_EXE_clone-pool")`) end to end:
  acquire with `--session` and an absolute `dest` → `sessions --json`
  shows one record → commit → release `--session` → `sessions --json`
  is `[]`; plus a regression case for a **relative** `dest`, asserting
  the stored record's `dest` is absolute and survives a `sessions` query
  from a different working directory.
- `cargo test` and `cargo clippy --all-targets -- -D warnings` (this
  repo's `.githooks/pre-commit` and `pre-push` enforce both already).
- Manual smoke test (extending the existing README quickstart): acquire
  with `--session`, make dirty changes, attempt to stop the session →
  blocked with the expected message, commit, release, attempt to stop
  again → allowed. Run once under Claude Code and once under the
  installed Codex app, since Stop-hook blocking semantics are documented
  and confirmed for Claude Code but only inferred (via shared plugin
  loading) for the Codex app.

## Closure plan

1. This design doc and the implementation plan are committed on the
   `session-ownership-plugin-v2` branch in a worktree, stacked on top of
   the `toolchain-lint-cleanup` branch (which brings `main`'s pre-existing
   test suite into compliance with the toolchain installed on this
   machine — a separate, independently reviewable concern) — already
   approved in conversation, so no separate review cycle for the doc
   commit itself.
2. Implementation proceeds on the same branch/worktree via
   subagent-driven development.
3. `cargo test` and `cargo clippy --all-targets -- -D warnings` must pass
   (enforced by this repo's own pre-commit/pre-push hooks).
4. Manual smoke test end-to-end, under both Claude Code and the Codex
   app, as described above.
5. Show `git diff main..HEAD` (which will include the
   `toolchain-lint-cleanup` commit until that branch is merged first)
   and the updated README for user review.
6. Wait for explicit user approval before merging either branch — per
   this session's own instructions, branches are left for review rather
   than merged unilaterally, and are not described as complete/done
   while they remain unmerged.
