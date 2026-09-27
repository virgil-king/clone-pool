# Session Ownership Registry & Agent Plugin Implementation Plan (v2)

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Give `clone-pool` a durable per-session ownership registry, and ship a Claude Code plugin (skill + `SessionStart`/`Stop` hooks) that teaches an agent to acquire a pooled clone under its own session and blocks the agent from ending its turn until it commits/discards and releases everything it still owns — safely inert for orchestrator-managed sessions (e.g. curia) that never call this CLI themselves.

**Architecture:** The crate is intentionally single-file (`src/lib.rs`, ~8.7k lines) — this plan adds to it in place rather than introducing new modules. `PoolLock` (an existing private struct with `acquire`/`acquire_retain`/`acquire_file`) gains a third lock variant (`acquire_session`) and a `file()` accessor. A new section (`OwnershipRecord` + `record_ownership`/`clear_ownership`/`list_ownership`) uses it to maintain one JSON file per session under a state directory. `src/main.rs` gains `--session` on `acquire`/`release` and a new `sessions` subcommand that a plugin's `Stop` hook shells out to. The plugin itself is new top-level directories in this repo, mirroring `vecmem`'s bundled-plugin layout including its repo-root marketplace manifest.

**Tech Stack:** Rust (existing crate deps: `clap`, `libc`, `serde`, `serde_json`, `tracing` — all already present, no new dependencies needed), bash + `jq` for the plugin's hook scripts.

**Spec:** `docs/2026-09-13-session-ownership-plugin-design.md`

## Global Constraints

- No new Cargo dependencies — `serde`, `serde_json`, `libc`, `tracing` are already in `Cargo.toml`.
- No new source files/modules — this crate is single-file by established convention; all new Rust code lives in `src/lib.rs` and `src/main.rs`.
- New functions return `Result<_, CloneError>` (not `io::Result`), matching the crate's current error convention (`impl From<io::Error> for CloneError` already exists at `src/lib.rs:3295`, so `?` composes).
- `cargo test` and `cargo clippy --all-targets -- -D warnings` must pass before every commit (this repo's `.githooks/pre-commit` enforces both automatically — do not use `--no-verify`).
- CLI exit codes stay `0` success / `1` operation failure / `2` bad arguments; errors to stderr, normal output to stdout (existing convention).
- `--session` is optional and symmetric on `acquire` and `release`: omitting it on either must not change any other existing behavior of either command — 100% backward compatible for non-agent callers.
- The `Stop` hook (`plugin/scripts/stop-guard.sh`) must never call `release`/`discard` itself, and must fail open (exit 0, no stderr) for any session with no `session_id`, no outstanding records, or `clone-pool` missing from `$PATH` — including malformed JSON on stdin.
- `dest`/`clone_dir` must be canonicalized at the CLI boundary (`src/main.rs`) before being recorded/used to clear a record — this is a Critical correctness requirement (a relative path's existence check is cwd-dependent, and the `Stop` hook may query from a different cwd than the `acquire` call).
- Pure reads (`list_ownership`, and `clear_ownership` when nothing matches) must never create a session file that didn't already exist.
- No support for the standalone open-source Codex CLI; only the Claude Code plugin/hook spec (also loaded verbatim by the ChatGPT Codex app already installed on this machine) is targeted.

---

### Task 1: Extend `PoolLock` with a session-lock variant

**Files:**
- Modify: `src/lib.rs` — the `PoolLock` struct and `impl PoolLock` block (currently around line 152-220; find it by searching for `struct PoolLock`)

**Interfaces:**
- Produces: `PoolLock::acquire_session(state_file: &Path) -> io::Result<Self>` and `fn file(&mut self) -> &mut File`, for Task 2 to consume.

This is a pure addition — no existing method's behavior changes, no existing call site is touched.

- [ ] **Step 1: Rename the `_file` field and add an accessor**

Find:
```rust
struct PoolLock {
    _file: File,
}
```
Change to:
```rust
struct PoolLock {
    file: File,
}
```

Find every place inside `impl PoolLock` that constructs `Self { _file: file }` (there is exactly one, inside `acquire_file`) and change it to `Self { file }`.

Add, inside `impl PoolLock` (anywhere in the block, e.g. right after `acquire_file`):
```rust
    /// Access the locked file for reading/writing its contents.
    fn file(&mut self) -> &mut File {
        &mut self.file
    }
```

- [ ] **Step 2: Add `acquire_session`**

Add, inside `impl PoolLock`, right after `acquire_retain` (mirror its structure exactly — same `debug!` logging pattern, same `create_dir_all` + `acquire_file` shape):
```rust
    /// Acquire the session-ownership-registry lock for `state_file`.
    /// Blocks until available. Creates the parent directory and the file
    /// itself if needed. Locks a file under the session-registry's own
    /// state directory (entirely outside any pool's directory tree) — it
    /// never nests with the pool lock or the retain lock.
    fn acquire_session(state_file: &Path) -> io::Result<Self> {
        debug!(
            target: "clone_pool::lock",
            state_file = %state_file.display(),
            "PoolLock: acquiring session flock"
        );
        if let Some(parent) = state_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let lock = Self::acquire_file(state_file, "session")?;
        debug!(target: "clone_pool::lock", "PoolLock: session flock acquired");
        Ok(lock)
    }
```

- [ ] **Step 3: Build and test**

Run: `cargo build --all-targets`
Expected: compiles cleanly. `acquire_session` and `file()` will show as unused — that's expected and fine for this step; Task 2 consumes them next, in the same crate before any commit, so no dead-code warning will actually land in a commit. If you commit this task in isolation and clippy complains about dead code, that means Task 2 hasn't been merged into your working tree yet — see the note on task granularity below.

**Note on committing this task:** because `cargo clippy --all-targets -- -D warnings` runs repo-wide (not diff-scoped) via the pre-commit hook, and unused private methods are a hard clippy error, **Task 1 and Task 2 must be committed together as a single commit** — do not attempt to commit Task 1 alone. Proceed directly to Task 2 before running `cargo test`/`cargo clippy`/committing.

---

### Task 2: Session-ownership registry (in `src/lib.rs`)

**Files:**
- Modify: `src/lib.rs` — crate-level doc comment (lines 1-61: add a new `## Session ownership` subsection, mirroring the existing `## Locking` subsection's style), plus a new code section inserted immediately before the `pub mod testing` block (find it by searching for `/// Test-only entry points.`)
- Modify: `src/lib.rs` — the existing `#[cfg(test)] mod tests` block (search for `mod tests {`): add new test functions

**Interfaces:**
- Consumes: `PoolLock::acquire_session`/`file()` from Task 1 (same file, same commit).
- Produces (for Task 3's CLI to consume):
  - `pub struct OwnershipRecord { pub pool_dir: PathBuf, pub name: String, pub dest: PathBuf, pub commit: String, pub acquired_at: u64 }`
  - `impl OwnershipRecord { pub fn new(pool_dir: PathBuf, name: String, dest: PathBuf, commit: String) -> Self }` (stamps `acquired_at` as current Unix seconds internally)
  - `pub fn record_ownership(state_dir: &Path, session_id: &str, record: OwnershipRecord) -> Result<(), CloneError>`
  - `pub fn clear_ownership(state_dir: &Path, session_id: &str, dest: &Path) -> Result<(), CloneError>` (no-op, not an error, if no matching record; does not create a file if the session has none)
  - `pub fn list_ownership(state_dir: &Path, session_id: &str) -> Result<Vec<OwnershipRecord>, CloneError>` (returns `Ok(vec![])` without creating a file if the session has none)

- [ ] **Step 1: Add the crate-doc subsection**

In the module doc comment (top of `src/lib.rs`), find the `## Locking` subsection (starts around line 24 with `//! ## Locking`) and ends right before `//! # Example` (around line 41). Add a new subsection immediately after the `## Locking` block's last line and before `//! # Example`:

```rust
//!
//! ## Session ownership
//!
//! [`record_ownership`], [`clear_ownership`], and [`list_ownership`]
//! durably track which clones a *session id* (an opaque caller-supplied
//! string — in practice a Claude Code session id) has acquired but not
//! yet released. This is unrelated to [`RepoPool::reclaim_orphans_in`]'s
//! process-PID-based crash recovery: a session id doesn't correspond to
//! one OS process, so PID liveness can't answer "does this session still
//! own this clone." One JSON file per session under a caller-chosen state
//! directory, guarded by a third [`PoolLock`] variant that never nests
//! with the pool or retain locks.
```

- [ ] **Step 2: Write the failing tests**

In the existing `#[cfg(test)] mod tests { use super::*; ... }` block, add these test functions (anywhere inside the module; near the end is fine):

```rust
    fn ownership_record_for(dest: &Path) -> OwnershipRecord {
        OwnershipRecord::new(
            PathBuf::from("/pool"),
            "myrepo".to_string(),
            dest.to_path_buf(),
            "deadbeef".to_string(),
        )
    }

    #[test]
    fn ownership_record_then_list_round_trips() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dest = tmp.path().join("dest");
        std::fs::create_dir(&dest).unwrap();
        record_ownership(tmp.path(), "sess1", ownership_record_for(&dest)).unwrap();

        let records = list_ownership(tmp.path(), "sess1").unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].dest, dest);
        assert_eq!(records[0].name, "myrepo");
    }

    #[test]
    fn ownership_clear_removes_matching_record() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dest = tmp.path().join("dest");
        std::fs::create_dir(&dest).unwrap();
        record_ownership(tmp.path(), "sess1", ownership_record_for(&dest)).unwrap();

        clear_ownership(tmp.path(), "sess1", &dest).unwrap();

        assert!(list_ownership(tmp.path(), "sess1").unwrap().is_empty());
    }

    #[test]
    fn ownership_clear_is_noop_when_absent_and_creates_no_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        clear_ownership(tmp.path(), "sess1", Path::new("/nope")).unwrap();
        assert!(!tmp.path().join("sess1.json").exists());
    }

    #[test]
    fn ownership_list_on_unknown_session_creates_no_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        assert!(list_ownership(tmp.path(), "never-seen").unwrap().is_empty());
        assert!(!tmp.path().join("never-seen.json").exists());
    }

    #[test]
    fn ownership_list_prunes_records_whose_absolute_dest_no_longer_exists() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dest = tmp.path().join("dest");
        std::fs::create_dir(&dest).unwrap();
        record_ownership(tmp.path(), "sess1", ownership_record_for(&dest)).unwrap();

        std::fs::remove_dir(&dest).unwrap();

        assert!(list_ownership(tmp.path(), "sess1").unwrap().is_empty());
    }

    #[test]
    fn ownership_list_never_prunes_a_relative_dest() {
        let tmp = tempfile::TempDir::new().unwrap();
        let relative = PathBuf::from("relative/path/does/not/exist");
        record_ownership(tmp.path(), "sess1", ownership_record_for(&relative)).unwrap();

        let records = list_ownership(tmp.path(), "sess1").unwrap();
        assert_eq!(records.len(), 1, "a relative dest must never be pruned");
    }

    #[test]
    fn ownership_rejects_invalid_session_id() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dest = tmp.path().join("dest");
        std::fs::create_dir(&dest).unwrap();
        assert!(record_ownership(tmp.path(), "", ownership_record_for(&dest)).is_err());
        assert!(record_ownership(tmp.path(), "../escape", ownership_record_for(&dest)).is_err());
        assert!(record_ownership(tmp.path(), "a/b", ownership_record_for(&dest)).is_err());
    }

    #[test]
    fn ownership_concurrent_record_calls_do_not_corrupt_the_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        let state_dir = tmp.path().to_path_buf();
        let dests: Vec<PathBuf> = (0..8)
            .map(|i| {
                let d = tmp.path().join(format!("dest{i}"));
                std::fs::create_dir(&d).unwrap();
                d
            })
            .collect();

        std::thread::scope(|scope| {
            for dest in &dests {
                let state_dir = state_dir.clone();
                scope.spawn(move || {
                    record_ownership(&state_dir, "sess1", ownership_record_for(dest)).unwrap();
                });
            }
        });

        let records = list_ownership(&state_dir, "sess1").unwrap();
        assert_eq!(records.len(), 8);
    }
```

- [ ] **Step 3: Run the tests to verify they fail to compile**

Run: `cargo test --lib ownership`
Expected: compile error — `OwnershipRecord`, `record_ownership`, `clear_ownership`, `list_ownership` are not yet defined.

- [ ] **Step 4: Implement**

Find `/// Test-only entry points.` (the doc comment immediately before `pub mod testing`). Insert the following new section immediately **before** that doc comment (i.e., after the last existing free function and before `pub mod testing`):

```rust
/// A single acquired-but-not-yet-released clone, owned by one session.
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
    pub fn new(pool_dir: PathBuf, name: String, dest: PathBuf, commit: String) -> Self {
        Self {
            pool_dir,
            name,
            dest,
            commit,
            acquired_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        }
    }
}

fn validate_session_id(session_id: &str) -> io::Result<()> {
    if session_id.is_empty() || session_id.contains(['/', '\\']) || session_id.contains("..") {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid session id: {session_id:?}"),
        ));
    }
    Ok(())
}

fn session_file(state_dir: &Path, session_id: &str) -> PathBuf {
    state_dir.join(format!("{session_id}.json"))
}

/// Read all records for the locked session file, pruning (and persisting
/// the removal of) any whose `dest` is an absolute path that no longer
/// exists on disk. A relative `dest` is never pruned.
fn read_ownership_pruned(lock: &mut PoolLock) -> io::Result<Vec<OwnershipRecord>> {
    let mut contents = String::new();
    lock.file().read_to_string(&mut contents)?;
    let records: Vec<OwnershipRecord> = if contents.trim().is_empty() {
        Vec::new()
    } else {
        serde_json::from_str(&contents).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
    };
    let (kept, pruned): (Vec<_>, Vec<_>) = records
        .into_iter()
        .partition(|r| !r.dest.is_absolute() || r.dest.exists());
    if !pruned.is_empty() {
        write_ownership_all(lock, &kept)?;
    }
    Ok(kept)
}

fn write_ownership_all(lock: &mut PoolLock, records: &[OwnershipRecord]) -> io::Result<()> {
    let json = serde_json::to_string_pretty(records)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let file = lock.file();
    file.seek(std::io::SeekFrom::Start(0))?;
    file.set_len(0)?;
    file.write_all(json.as_bytes())?;
    file.flush()
}

/// Record that `session_id` now owns `record`.
pub fn record_ownership(
    state_dir: &Path,
    session_id: &str,
    record: OwnershipRecord,
) -> Result<(), CloneError> {
    validate_session_id(session_id)?;
    let mut lock = PoolLock::acquire_session(&session_file(state_dir, session_id))?;
    let mut records = read_ownership_pruned(&mut lock)?;
    records.push(record);
    write_ownership_all(&mut lock, &records)?;
    Ok(())
}

/// Clear the ownership record for `dest` under `session_id`, if any.
/// No-op (not an error) if `session_id` has no such record — and does not
/// create a session file that didn't already exist.
pub fn clear_ownership(state_dir: &Path, session_id: &str, dest: &Path) -> Result<(), CloneError> {
    validate_session_id(session_id)?;
    let path = session_file(state_dir, session_id);
    if !path.exists() {
        return Ok(());
    }
    let mut lock = PoolLock::acquire_session(&path)?;
    let mut records = read_ownership_pruned(&mut lock)?;
    let before = records.len();
    records.retain(|r| r.dest != dest);
    if records.len() != before {
        write_ownership_all(&mut lock, &records)?;
    }
    Ok(())
}

/// List outstanding ownership records for `session_id`. Self-heals: any
/// record whose absolute `dest` no longer exists is dropped and the file
/// rewritten. Does not create a session file that didn't already exist.
pub fn list_ownership(state_dir: &Path, session_id: &str) -> Result<Vec<OwnershipRecord>, CloneError> {
    validate_session_id(session_id)?;
    let path = session_file(state_dir, session_id);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let mut lock = PoolLock::acquire_session(&path)?;
    Ok(read_ownership_pruned(&mut lock)?)
}

```

You'll also need `use std::io::{Read, Seek, Write};` — check the existing top-of-file `use` block; `std::io` is already imported as `io`, but `Read`/`Seek`/`Write` traits need to be in scope for `.read_to_string()`/`.seek()`/`.write_all()`/`.flush()` to resolve as method calls. Add `use std::io::{Read, Seek, Write};` to the existing `use` block near the top of the file (alongside the existing `use std::io;`).

- [ ] **Step 5: Run the tests to verify they pass**

Run: `cargo test --lib ownership`
Expected: all 8 new tests pass.

- [ ] **Step 6: Run the full suite and clippy**

Run: `cargo test && cargo clippy --all-targets -- -D warnings`
Expected: all tests pass (existing + 8 new), no warnings (this also covers Task 1's `acquire_session`/`file()` now being used, so no dead-code warning).

- [ ] **Step 7: Commit (Task 1 + Task 2 together)**

```bash
git add src/lib.rs
git commit -m "feat: add durable per-session clone-ownership registry

Adds a third PoolLock variant (acquire_session) alongside the
existing pool/retain locks, and a session-ownership registry built
on it: one JSON file per session under a caller-chosen state
directory. record_ownership/clear_ownership/list_ownership let a
caller track and query which clones a session still has acquired.
list_ownership self-heals by pruning records whose absolute dest no
longer exists on disk; a relative dest is never pruned (the CLI
layer is responsible for always storing absolute paths). Pure reads
never create a session file that didn't already exist."
```

---

### Task 3: CLI — session-aware acquire/release + `sessions` subcommand

**Files:**
- Modify: `src/main.rs`
- Modify: `README.md` (Commands table + a short new section)
- Create: `tests/session_ownership_cli.rs`

**Interfaces:**
- Consumes: `clone_pool::{OwnershipRecord, record_ownership, clear_ownership, list_ownership}` from Task 2.
- Produces: the `clone-pool acquire ... --session <id>`, `clone-pool release ... --session <id>`, and `clone-pool sessions <id> [--json]` CLI surface that the plugin's hook scripts (Task 4/5) and skill (Task 6) depend on.

- [ ] **Step 1: Add `--session` to `Acquire`/`Release`, and a new `Sessions` subcommand**

In `src/main.rs`, in the `Command` enum, add a field to the `Acquire` variant:
```rust
        /// Session id to record ownership under. Pairs with `release --session`.
        #[arg(long)]
        session: Option<String>,
```
and to the `Release` variant:
```rust
        /// Session id to clear ownership for. Must match the id passed to `acquire`.
        #[arg(long)]
        session: Option<String>,
```

Add a new variant alongside `Clean`:
```rust
    /// List outstanding clone-pool ownership records for a session.
    Sessions {
        session_id: String,
        #[arg(long)]
        json: bool,
    },
```

- [ ] **Step 2: Add a `state_dir()` helper and wire imports**

Update the `use clone_pool::...` line at the top of `src/main.rs` to also import `clear_ownership, list_ownership, record_ownership, OwnershipRecord` alongside whatever it already imports (`Pool`, `CloneError`, etc. — keep those).

Add a free function:
```rust
fn state_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("CLONE_POOL_STATE_DIR") {
        return PathBuf::from(dir);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".clone-pool").join("sessions")
}
```

- [ ] **Step 3: Update `run()`'s match arms**

Update the `Command::Acquire` and `Command::Release` arms to destructure and pass the new `session` field through to `cmd_acquire`/`cmd_release`, and add:
```rust
        Command::Sessions { session_id, json } => cmd_sessions(&session_id, json),
```
alongside the existing `Command::Clean { ... } => ...` arm.

- [ ] **Step 4: Update `cmd_acquire` and `cmd_release`, add `cmd_sessions`**

Update `cmd_acquire` to take an added `session: Option<&str>` parameter. After the existing `repo.allocate(dest, commit)?;` call succeeds, add:
```rust
    if let Some(session_id) = session {
        let absolute_dest = dest
            .canonicalize()
            .or_else(|_| std::env::current_dir().map(|cwd| cwd.join(dest)))?;
        let record = OwnershipRecord::new(
            pool_dir.to_path_buf(),
            name.to_string(),
            absolute_dest,
            commit.to_string(),
        );
        record_ownership(&state_dir(), session_id, record)?;
    }
```

Update `cmd_release` to take an added `session: Option<&str>` parameter. **Before** the existing release call (`Pool::open(pool_dir).repo(name).adopt(clone_dir)?.release()?;`), compute the canonicalized path (only when `session` is `Some`, so a plain release without `--session` pays no extra cost):
```rust
    if let Some(session_id) = session {
        let absolute_clone_dir = clone_dir
            .canonicalize()
            .or_else(|_| std::env::current_dir().map(|cwd| cwd.join(clone_dir)))?;
        Pool::open(pool_dir).repo(name).adopt(clone_dir)?.release()?;
        clear_ownership(&state_dir(), session_id, &absolute_clone_dir)?;
    } else {
        Pool::open(pool_dir).repo(name).adopt(clone_dir)?.release()?;
    }
```
(Canonicalize *before* release — afterward the directory has been renamed away into the pool and canonicalization would fail or resolve to nothing.)

Add `cmd_sessions`:
```rust
fn cmd_sessions(session_id: &str, json: bool) -> Result<(), CliError> {
    let records = list_ownership(&state_dir(), session_id)?;
    if json {
        let out = serde_json::to_string(&records).map_err(|e| CliError::Operation(e.to_string()))?;
        println!("{}", out);
    } else {
        for r in &records {
            println!(
                "{}  pool={}  name={}  commit={}  acquired_at={}",
                r.dest.display(),
                r.pool_dir.display(),
                r.name,
                r.commit,
                r.acquired_at
            );
        }
    }
    Ok(())
}
```

You'll need `serde_json` usable from `main.rs` — it's already a crate dependency (used by `lib.rs`), so `serde_json::to_string(...)` resolves without any `Cargo.toml` change; no `use serde_json;` needed since the call is fully qualified.

- [ ] **Step 5: Build**

Run: `cargo build --all-targets`
Expected: builds cleanly. Fix any signature mismatches against the exact code above if not (in particular, double check `CliError`'s existing `From<CloneError>` impl covers the new `?` usages — it already does, since `record_ownership`/`clear_ownership`/`list_ownership` return `Result<_, CloneError>`).

- [ ] **Step 6: Write the CLI integration test**

Create `tests/session_ownership_cli.rs`. Follow the pattern of the crate's existing integration tests (see `tests/local_only_repo.rs` for git-fixture setup style), but drive the actual CLI binary via `std::process::Command` and `env!("CARGO_BIN_EXE_clone-pool")`:

```rust
//! End-to-end CLI coverage for `acquire --session` / `release --session` /
//! `sessions`, run against the built `clone-pool` binary.

use std::path::Path;
use std::process::Command;

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_source_repo(dir: &Path) -> String {
    run_git(dir, &["init", "-q"]);
    run_git(dir, &["config", "user.email", "t@t.com"]);
    run_git(dir, &["config", "user.name", "t"]);
    std::fs::write(dir.join("file.txt"), "hi\n").unwrap();
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-q", "-m", "init"]);
    String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(dir)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string()
}

fn cli(state_dir: &Path, cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_clone-pool"))
        .args(args)
        .current_dir(cwd)
        .env("CLONE_POOL_STATE_DIR", state_dir)
        .output()
        .unwrap()
}

#[test]
fn absolute_dest_full_lifecycle_records_and_clears_ownership() {
    let tmp = tempfile::TempDir::new().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir(&src).unwrap();
    let sha = init_source_repo(&src);

    let pool = tmp.path().join("pool");
    let state = tmp.path().join("state");
    let dest = tmp.path().join("dest");

    let out = cli(
        &state,
        tmp.path(),
        &["add", pool.to_str().unwrap(), "myrepo", src.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let out = cli(
        &state,
        tmp.path(),
        &[
            "acquire",
            pool.to_str().unwrap(),
            "myrepo",
            dest.to_str().unwrap(),
            "--commit",
            &sha,
            "--session",
            "sess1",
        ],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let out = cli(&state, tmp.path(), &["sessions", "sess1", "--json"]);
    assert!(out.status.success());
    let json = String::from_utf8(out.stdout).unwrap();
    let records: serde_json::Value = serde_json::from_str(&json).unwrap();
    let arr = records.as_array().unwrap();
    assert_eq!(arr.len(), 1, "expected one outstanding record, got: {json}");
    assert_eq!(arr[0]["dest"], dest.canonicalize().unwrap().to_str().unwrap());

    std::fs::write(dest.join("file.txt"), "hi\nmore\n").unwrap();
    run_git(&dest, &["commit", "-q", "-am", "wip"]);

    let out = cli(
        &state,
        tmp.path(),
        &[
            "release",
            dest.to_str().unwrap(),
            pool.to_str().unwrap(),
            "myrepo",
            "--session",
            "sess1",
        ],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    let out = cli(&state, tmp.path(), &["sessions", "sess1", "--json"]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "[]");
}

#[test]
fn relative_dest_is_recorded_as_absolute_and_survives_read_from_different_cwd() {
    let tmp = tempfile::TempDir::new().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir(&src).unwrap();
    let sha = init_source_repo(&src);

    let pool = tmp.path().join("pool");
    let state = tmp.path().join("state");
    let work_a = tmp.path().join("work_a");
    std::fs::create_dir(&work_a).unwrap();
    let work_b = tmp.path().join("work_b");
    std::fs::create_dir(&work_b).unwrap();

    let out = cli(
        &state,
        tmp.path(),
        &["add", pool.to_str().unwrap(), "myrepo", src.to_str().unwrap()],
    );
    assert!(out.status.success());

    // Acquire with a RELATIVE dest, run from work_a.
    let out = cli(
        &state,
        &work_a,
        &[
            "acquire",
            pool.to_str().unwrap(),
            "myrepo",
            "relative-dest",
            "--commit",
            &sha,
            "--session",
            "sess2",
        ],
    );
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));

    // Query from a DIFFERENT cwd (work_b), where "relative-dest" doesn't resolve.
    let out = cli(&state, &work_b, &["sessions", "sess2", "--json"]);
    assert!(out.status.success());
    let json = String::from_utf8(out.stdout).unwrap();
    let records: serde_json::Value = serde_json::from_str(&json).unwrap();
    let arr = records.as_array().unwrap();
    assert_eq!(
        arr.len(),
        1,
        "relative-dest record must survive a query from a different cwd, got: {json}"
    );
    let stored_dest = arr[0]["dest"].as_str().unwrap();
    assert!(
        Path::new(stored_dest).is_absolute(),
        "stored dest must be absolute despite a relative CLI argument, got: {stored_dest}"
    );
}
```

Add `serde_json` to `[dev-dependencies]` if it isn't already resolvable from an integration test — check `Cargo.toml` first; it's already a normal `[dependencies]` entry, and integration tests can use any of the crate's own dependencies, so no `Cargo.toml` change should be needed. Verify this by building the test; only add a dev-dependency if the build actually fails on missing `serde_json` in test scope.

- [ ] **Step 7: Run the new tests**

Run: `cargo test --test session_ownership_cli`
Expected: both tests pass.

- [ ] **Step 8: Update README**

In `README.md`'s Commands table, change the `acquire` and `release` rows and add a `sessions` row:

```markdown
| `acquire <pool-dir> <name> <dest> --commit <sha> [--session <id>]` | Allocate a clone at `<dest>`, checked out to `<sha>`. With `--session`, records durable ownership (canonicalized to an absolute path) so `sessions`/a `Stop` hook can find it later. |
| `release <clone-dir> <pool-dir> <name> [--session <id>]` | Return a clone to the pool's recycled slots. Fails on dirty tracked files. With `--session`, clears the ownership record from `acquire --session` (must match). |
| `sessions <session-id> [--json]` | List clones a session still owns (acquired but not released). Empty output means nothing outstanding. |
```

Add a new section after "## Library use" and before "## Caveats":

```markdown
## Session ownership & the agent plugin

`acquire --session <id>` / `release --session <id>` record and clear a
durable ownership entry (one JSON file per session under
`$CLONE_POOL_STATE_DIR`, default `~/.clone-pool/sessions`), so a later
process can ask `clone-pool sessions <id>` what that session still owns.
This is unrelated to `RepoPool::reclaim_orphans_in`'s process-PID-based
crash recovery — a session id doesn't correspond to one OS process.

`plugin/` bundles this into a Claude Code plugin (also loadable by the
ChatGPT Codex app) that teaches an agent this workflow via a skill, and
enforces it with a `Stop` hook that blocks the agent from ending its
current turn while it still owns an unreleased clone. Install it locally
with `/plugin marketplace add <path-to-this-repo>` then `/plugin install
clone-pool@clone-pool` in Claude Code, or `--plugin-dir
<path-to-this-repo>/plugin` for ad-hoc local testing. See
`plugin/skills/using-clone-pool/SKILL.md`.
```

- [ ] **Step 9: Run full checks and commit**

Run: `cargo test && cargo clippy --all-targets -- -D warnings`
Expected: all pass, no warnings.

```bash
git add src/main.rs README.md tests/session_ownership_cli.rs
git commit -m "feat: session-aware acquire/release + sessions subcommand

acquire/release gain an optional --session flag that records/clears a
durable ownership entry, canonicalizing dest/clone_dir to an absolute
path first so the record survives being queried from a different
working directory than the one that acquired it. New \`sessions <id>
[--json]\` subcommand lists what a session still owns, for a Stop
hook to enforce release against. Includes end-to-end CLI coverage,
including a regression test for the relative-dest case."
```

---

### Task 4: Plugin scaffolding + `SessionStart` hook

**Files:**
- Create: `.claude-plugin/marketplace.json` (repo root — a new top-level `.claude-plugin/` directory, separate from `plugin/.claude-plugin/`)
- Create: `plugin/.claude-plugin/plugin.json`
- Create: `plugin/hooks/hooks.json`
- Create: `plugin/scripts/session-env.sh`

**Interfaces:**
- Produces: `$CLONE_POOL_SESSION_ID`, exported into every subsequent Bash tool call for the session — consumed by Task 6's skill instructions and indirectly relied upon (as the same `session_id` the `Stop` hook receives) by Task 5.

- [ ] **Step 1: Create `.claude-plugin/marketplace.json`** (repo root)

```json
{
  "$schema": "https://anthropic.com/claude-code/marketplace.schema.json",
  "name": "clone-pool",
  "description": "Pool of reusable git clones with commit-addressed allocation and release",
  "owner": {
    "name": "virgil"
  },
  "plugins": [
    {
      "name": "clone-pool",
      "description": "Acquire and release pooled git clones as an agent session, with a Stop hook that enforces commit + release before ending your turn.",
      "version": "0.1.0",
      "author": {
        "name": "virgil"
      },
      "source": "./plugin"
    }
  ]
}
```

- [ ] **Step 2: Create `plugin/.claude-plugin/plugin.json`**

```json
{
  "name": "clone-pool",
  "version": "0.1.0",
  "description": "Acquire and release pooled git clones as an agent session, with a Stop hook that enforces commit + release before ending your turn."
}
```

- [ ] **Step 3: Create `plugin/hooks/hooks.json`**

```json
{
  "hooks": {
    "SessionStart": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "bash ${CLAUDE_PLUGIN_ROOT}/scripts/session-env.sh"
          }
        ]
      }
    ],
    "Stop": [
      {
        "hooks": [
          {
            "type": "command",
            "command": "bash ${CLAUDE_PLUGIN_ROOT}/scripts/stop-guard.sh"
          }
        ]
      }
    ]
  }
}
```

(The `Stop` entry references `scripts/stop-guard.sh`, created in Task 5 — `hooks.json` for both events is written now so this file only needs to be authored once.)

- [ ] **Step 4: Create `plugin/scripts/session-env.sh`**

```bash
#!/usr/bin/env bash
# Write CLONE_POOL_SESSION_ID to CLAUDE_ENV_FILE so every subsequent Bash
# tool call in this session can pass it as `clone-pool acquire/release
# --session`. Guarded against overwriting on a resumed session.
set -euo pipefail

if [ -z "${CLONE_POOL_SESSION_ID:-}" ]; then
  jq -r '"export CLONE_POOL_SESSION_ID=\(.session_id)"' >> "$CLAUDE_ENV_FILE"
fi
```

Make it executable:
```bash
chmod +x plugin/scripts/session-env.sh
```

- [ ] **Step 5: Test the script directly**

Run:
```bash
tmp=$(mktemp)
echo '{"session_id":"abc123"}' | CLAUDE_ENV_FILE="$tmp" bash plugin/scripts/session-env.sh
cat "$tmp"
```
Expected: the file contains exactly `export CLONE_POOL_SESSION_ID=abc123`.

Then test the resume guard:
```bash
echo '{"session_id":"different"}' | CLONE_POOL_SESSION_ID=abc123 CLAUDE_ENV_FILE="$tmp" bash plugin/scripts/session-env.sh
cat "$tmp"
rm "$tmp"
```
Expected: the file is unchanged — still exactly one line, `export CLONE_POOL_SESSION_ID=abc123` (the second run must not append a second export for `different`).

- [ ] **Step 6: Commit**

```bash
git add .claude-plugin/marketplace.json plugin/.claude-plugin/plugin.json plugin/hooks/hooks.json plugin/scripts/session-env.sh
git commit -m "feat: scaffold clone-pool agent plugin with SessionStart hook

Adds a repo-root marketplace.json (mirroring vecmem's, so the plugin
is actually installable via /plugin marketplace add), plugin.json,
hooks.json (SessionStart + a Stop entry pointing at the not-yet-
created stop-guard.sh, added next), and session-env.sh, which
exports CLONE_POOL_SESSION_ID into every Bash tool call for the
session so acquire/release --session can reference it."
```

---

### Task 5: `Stop` hook (`stop-guard.sh`)

**Files:**
- Create: `plugin/scripts/stop-guard.sh`

**Interfaces:**
- Consumes: `clone-pool sessions <id> --json` (Task 3) on `$PATH`.
- Produces: the enforcement behavior the skill (Task 6) documents to agents.

- [ ] **Step 1: Create `plugin/scripts/stop-guard.sh`**

```bash
#!/usr/bin/env bash
# Block the agent's turn from ending while it still owns unreleased
# clone-pool clones. Read-only: never calls release/discard itself.
# Fails open (exit 0) for any session not using clone-pool, or if the
# binary isn't installed, or on malformed stdin.
set -uo pipefail

input=$(cat)
session_id=$(printf '%s' "$input" | jq -r '.session_id // empty' 2>/dev/null) || exit 0

if [ -z "$session_id" ]; then
  exit 0
fi

if ! command -v clone-pool >/dev/null 2>&1; then
  exit 0
fi

records=$(clone-pool sessions "$session_id" --json 2>/dev/null) || exit 0

if [ -z "$records" ] || [ "$records" = "[]" ]; then
  exit 0
fi

{
  echo "This session still owns clone-pool clone(s) that must be committed (or discarded) and released before your turn can end:"
  echo "$records" | jq -r '.[] | "  - \(.dest)  (pool: \(.pool_dir) \(.name))"'
  echo
  echo "For each: commit your changes (git add first -- release deletes untracked files) or run \`clone-pool discard <dest> <pool_dir> <name>\` to abandon them, then run:"
  echo "  clone-pool release <dest> <pool_dir> <name> --session \"$session_id\""
} >&2
exit 2
```

Make it executable:
```bash
chmod +x plugin/scripts/stop-guard.sh
```

- [ ] **Step 2: Build the CLI binary for the test steps**

Run: `cargo build --quiet`

- [ ] **Step 3: Test — no session_id in input**

Run:
```bash
echo '{}' | bash plugin/scripts/stop-guard.sh
echo "exit=$?"
```
Expected: `exit=0`, no stderr output.

- [ ] **Step 4: Test — malformed JSON on stdin**

Run:
```bash
echo 'not json' | bash plugin/scripts/stop-guard.sh 2>/tmp/stopguard_stderr
echo "exit=$?"
cat /tmp/stopguard_stderr
wc -c /tmp/stopguard_stderr
```
Expected: `exit=0`, and `/tmp/stopguard_stderr` is empty (0 bytes) — no raw `jq` parse error leaks out.

- [ ] **Step 5: Test — clone-pool not on PATH**

Run:
```bash
echo '{"session_id":"sess2"}' | PATH=/usr/bin:/bin bash plugin/scripts/stop-guard.sh
echo "exit=$?"
```
Expected: `exit=0` (assumes `clone-pool` is not actually installed under `/usr/bin` or `/bin`; if it is on this machine, use a PATH value that genuinely excludes it — e.g. check `which clone-pool` first and pick a PATH without that directory).

- [ ] **Step 6: Test — no outstanding records**

Run:
```bash
export PATH="$PWD/target/debug:$PATH"
tmp=$(mktemp -d)
export CLONE_POOL_STATE_DIR="$tmp/state"
echo '{"session_id":"sess-empty"}' | bash plugin/scripts/stop-guard.sh
echo "exit=$?"
```
Expected: `exit=0`, no stderr output.

- [ ] **Step 7: Test — outstanding record blocks with the right message**

Run:
```bash
mkdir -p "$tmp/state" "$tmp/dest" "$tmp/pool"
cat > "$tmp/state/sess-blocked.json" <<EOF
[{"pool_dir":"$tmp/pool","name":"myrepo","dest":"$tmp/dest","commit":"deadbeef","acquired_at":0}]
EOF
echo '{"session_id":"sess-blocked"}' | bash plugin/scripts/stop-guard.sh
echo "exit=$?"
rm -rf "$tmp"
```
Expected: exits with `exit=2`; stderr includes the line `  - <tmp>/dest  (pool: <tmp>/pool myrepo)` and the final instruction line ending in `--session "sess-blocked"`.

- [ ] **Step 8: Commit**

```bash
git add plugin/scripts/stop-guard.sh
git commit -m "feat: add Stop hook enforcing clone-pool release before turn ends

Read-only enforcement: queries \`clone-pool sessions <id> --json\` and
blocks (exit 2) with instructions when anything is still outstanding.
Fails open (exit 0, no stderr) for sessions not using clone-pool, if
the binary isn't installed, or on malformed stdin JSON. Never calls
release/discard itself."
```

---

### Task 6: Skill (`using-clone-pool`)

**Files:**
- Create: `plugin/skills/using-clone-pool/SKILL.md`

**Interfaces:**
- Consumes: the exact CLI surface from Task 3 (`acquire --session`, `release --session`, `discard`, `sessions`) and the `$CLONE_POOL_SESSION_ID` variable from Task 4.

- [ ] **Step 1: Create `plugin/skills/using-clone-pool/SKILL.md`**

```markdown
---
name: using-clone-pool
description: This skill should be used when an agent needs an isolated, ADDITIONAL scratch git working copy to make changes in without touching its real checkout - e.g. to test a change, build in a sandbox, or hand work to a parallel worker - and clone-pool is available on PATH. Do not use this to re-acquire a working directory an external orchestrator (e.g. curia) already handed you - that directory is already a clone-pool allocation, and this skill is for acquiring something in addition to it. Also use this skill when a Stop hook blocks ending your turn because a clone-pool clone is still acquired: it explains how to commit or discard changes and release the clone.
---

Use `clone-pool` to get a disposable, commit-addressed git clone to work in, then release it back to the pool when done. Your turn cannot end while you still own an unreleased clone — release promptly, not at the end of a long task, to avoid getting blocked later.

## When NOT to use this

If your current working directory was already handed to you by an external orchestrator (for example, a `curia`-orchestrated implementer agent's working directory is already a clone-pool allocation the orchestrator acquired and will release itself), do not `clone-pool acquire` anything for that directory — it is not yours to acquire, and doing so is redundant. This skill is for an *additional* scratch clone beyond whatever you were already given, not a substitute for it.

## Session id

The plugin's own `SessionStart` hook exports `$CLONE_POOL_SESSION_ID` into every Bash tool call for this session. Always pass it as `--session "$CLONE_POOL_SESSION_ID"` on `acquire` and `release` — never invent or guess a session id.

## Bootstrap a pool (once per repo)

Skip this section if the pool and template already exist.

```bash
clone-pool add <pool-dir> <name> <source-url-or-path> [--branch <branch>]
```

Prints the resolved HEAD SHA. If the template already exists but might be missing a branch:

```bash
clone-pool ensure <pool-dir> <name> --branch <branch>
```

## Acquire a clone

```bash
clone-pool acquire <pool-dir> <name> <dest> --commit <sha> \
  --session "$CLONE_POOL_SESSION_ID"
```

`<dest>` must not already exist; its parent directory must. Work inside `<dest>` exactly as in a normal checkout.

## Commit before releasing

Release **deletes untracked files** as part of returning the clone to the pool. Before releasing, `git add` anything worth keeping and commit it — otherwise it is gone.

```bash
cd <dest>
git add -A
git commit -m "..."
```

## Release

```bash
clone-pool release <dest> <pool-dir> <name> --session "$CLONE_POOL_SESSION_ID"
```

Fails if tracked files still have uncommitted changes — commit them first.

## Abandoning work instead

To throw away in-progress work rather than commit it:

```bash
clone-pool discard <dest> <pool-dir> <name>
clone-pool release <dest> <pool-dir> <name> --session "$CLONE_POOL_SESSION_ID"
```

`discard` hard-resets and cleans `<dest>` so `release` will then succeed.

## Multiple clones in one session

Acquiring from several pools/repos in the same session is supported — each call with `--session "$CLONE_POOL_SESSION_ID"` is tracked independently, and all of them must be released before your turn can end.

## If a Stop hook blocks you

The plugin's `Stop` hook fires at the end of every turn (whenever you're about to yield control back to the user) — not only when the whole session ends. It lists every clone this session still owns, identified by `<dest>` (and its `<pool-dir>`/`<name>`), whenever one is outstanding. For each one listed: commit or discard as above, then release it. This is enforcement, not a suggestion — your turn cannot end with an outstanding clone, and a blocked stop repeats the same message until every listed clone is released, so address all of them before trying to finish your turn again. If a listed `<dest>` was deleted by other means, run `clone-pool sessions "$CLONE_POOL_SESSION_ID"` — outstanding records pointing at a missing absolute `<dest>` are pruned automatically the next time they're read.

## Checking what a session owns

```bash
clone-pool sessions "$CLONE_POOL_SESSION_ID"
clone-pool sessions "$CLONE_POOL_SESSION_ID" --json
```

Empty text output, or a `[]` JSON array, means nothing is outstanding.
```

- [ ] **Step 2: Verify command syntax matches the built CLI exactly**

Run:
```bash
cargo run --quiet -- acquire --help
cargo run --quiet -- release --help
cargo run --quiet -- discard --help
cargo run --quiet -- sessions --help
```
Expected: `acquire --help` and `release --help` both list a `--session <SESSION>` option; `discard --help` shows it now takes `<CLONE_DIR> <POOL_DIR> <NAME>` (three positionals, not just one); `sessions --help` lists a positional `<SESSION_ID>` and a `--json` flag — matching what `SKILL.md` documents. Fix `SKILL.md` if anything drifted from Task 3's actual flag names or Task 3's discovery of `discard`'s current signature.

- [ ] **Step 3: Scan for placeholder text**

Run:
```bash
grep -n "TODO\|TBD" plugin/skills/using-clone-pool/SKILL.md README.md
```
Expected: no matches (grep exits non-zero).

- [ ] **Step 4: Commit**

```bash
git add plugin/skills/using-clone-pool/SKILL.md
git commit -m "docs: add using-clone-pool skill

Teaches the full acquire -> work -> commit -> release lifecycle,
including the release-deletes-untracked-files edge, the discard path
for abandoning work, how to respond to a Stop-hook block, and
explicit guidance not to re-acquire a working directory an external
orchestrator (e.g. curia) already handed you."
```

---

## Closure (after all tasks)

Once all six tasks are committed on the `session-ownership-plugin-v2` branch:

1. Run `cargo test && cargo clippy --all-targets -- -D warnings` one final time on the whole branch.
2. Manually smoke-test the full enforcement loop end-to-end in an actual Claude Code session with the plugin installed locally (`claude --plugin-dir <path-to-clone-pool>/plugin` or the marketplace-install flow from the README's new section): acquire a clone with `--session "$CLONE_POOL_SESSION_ID"`, dirty it, attempt to end the turn (blocked, correct message), commit, release, attempt to end again (allowed). Repeat once under the installed Codex app.
3. Show `git diff main..HEAD` (note: this will include the `toolchain-lint-cleanup` branch's commit until that branch is separately merged) and the updated `README.md` to the user for review.
4. Wait for user approval before merging either branch — do not fast-forward-merge or push unilaterally.
