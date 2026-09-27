//! Reusable git clone pool: allocate clones at a base commit, do work,
//! release them back for reuse.
//!
//! The public API is three opaque handle types:
//!
//! - [`Pool`] — the pool's root directory; enumerates and groups repos.
//! - [`RepoPool`] — a single named repo's pool (template, recycled slots,
//!   retain repo, anchor, allocation records). Init, allocate, retain,
//!   reclaim, clean.
//! - [`AllocatedClone`] — a live allocation. Path access, head/resolve,
//!   cleanliness probes (`is_clean`, `has_uncommitted_changes`, and a
//!   structured `status` snapshot), reset, discard, fetch (from the
//!   template or any remote/URL), release.
//!
//! Construction is cheap (no I/O). On-disk state appears lazily as you
//! call methods. The pool is commit-addressed: allocation takes a base
//! commit SHA, and the anchor mechanism rejects clones released to the
//! wrong pool.
//!
//! Internal directory layout, lock semantics, and crash-recovery records
//! are implementation details — callers go through the handle types and
//! never touch paths directly.
//!
//! ## Locking
//!
//! Coordination uses two distinct advisory file locks (the details below
//! are a high-level overview; the exact mechanics remain internal):
//!
//! - **Pool lock** (`lock` file): serializes structural mutation of a
//!   repo's pool state. For [`RepoPool::allocate`] it is held only during
//!   the *claim* phase — initializing the anchor, writing the allocation
//!   record, and reserving a slot (either renaming a recycled slot into
//!   place or deciding to fresh-clone) — and released before the slow git
//!   work, so clone materialization (fetch / clone / reset / clean) runs
//!   lock-free and concurrent allocations proceed in parallel. It is also
//!   held by a pool's first-ever mirror build (a full, non-shallow origin
//!   fetch, taken only while no mirror yet exists to observe lock-free)
//!   and by the local worktree checkout step of [`RepoPool::tip_worktree`]
//!   and [`RepoPool::read_worktree`] — registering a linked worktree and
//!   creating a directory under the repo root. Both worktree calls resolve
//!   the target tip against origin *before* taking the lock, so that
//!   network round-trip never holds it.
//! - **Retain lock** (`retained.lock` file): a separate lock serializing
//!   operations on retain namespaces — retaining, borrowing, dropping, and
//!   swapping a read view's lease — because some of them read a
//!   namespace's refs and then write based on what they read, which git's
//!   per-ref transactions cannot order. The merged ledger does not take
//!   it: its entries are named by their own sha and never dropped. It is
//!   deliberately kept distinct from the pool lock and is held only across
//!   local work, never across network I/O.
//!
//! The two nest in one place only — pruning read views takes the retain
//! lock while holding the pool lock — and always in that order: no code
//! takes the pool lock while holding the retain lock, so they cannot
//! deadlock.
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
//! directory, guarded by a third `PoolLock` variant that never nests
//! with the pool or retain locks.
//!
//! # Example
//!
//! ```no_run
//! use clone_pool::Pool;
//! use std::path::Path;
//!
//! # fn main() -> std::io::Result<()> {
//! let pool = Pool::open("/tmp/mypool");
//! let repo = pool.repo("myrepo");
//!
//! // Idempotent pool init.
//! let sha = repo.init("https://github.com/foo/bar.git", Some("main"))?;
//!
//! // Allocate a clone, do work, release.
//! let clone = repo.allocate(Path::new("/tmp/work"), &sha)?;
//! assert!(clone.is_clean()?);
//! // ... edit / commit via clone.path() ...
//! clone.release()?;
//! # Ok(())
//! # }
//! ```

use std::collections::hash_map::DefaultHasher;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io;
use std::io::{Read, Seek, Write};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

// Ref-path construction for retention namespaces (`refs/retained/...`).
mod refname;

// Ref mutations applied as `update-ref --stdin` transactions.
mod reftxn;

/// Recycled-slot directory: `<repo_dir>/clones/`. Numbered slots (0, 1, ...).
fn clones_dir(repo_dir: &Path) -> PathBuf {
    repo_dir.join("clones")
}

/// JSON allocation-records directory: `<repo_dir>/allocated/`.
fn allocated_dir(repo_dir: &Path) -> PathBuf {
    repo_dir.join("allocated")
}

/// The non-shallow bare mirror: `<repo_dir>/pool.git/`. The pool's single
/// object store — it holds the origin branch tips, the
/// `refs/retained/wip/**` archive, and the durable
/// `refs/retained/merged/**` ledger. It is the source fresh slots clone
/// from and the repo the manager read view roots in. Being non-shallow,
/// it needs no shallow-graft synthesis for the read view.
fn mirror_dir(repo_dir: &Path) -> PathBuf {
    repo_dir.join("pool.git")
}

/// The pool's object store: the non-shallow bare mirror at
/// `<repo_dir>/pool.git/`. Fresh slots clone from it, read views root in
/// it, `origin` resolves against it, and the retained-WIP and merged
/// ledger refs live in it.
fn source_repo(repo_dir: &Path) -> PathBuf {
    mirror_dir(repo_dir)
}

/// Read-only tip worktree for `branch`: `<repo_dir>/tip-<branch>/`, where
/// `<branch>` is sanitized into a single filesystem-safe path component.
/// The worktree is a linked worktree of the template, so it shares the
/// template's object store and only its working tree costs disk.
fn tip_worktree_path(repo_dir: &Path, branch: &str) -> PathBuf {
    repo_dir.join(format!("tip-{}", sanitize_branch_component(branch)))
}

/// Turn a branch name into a single filesystem-safe path component.
/// ASCII alphanumerics, `.`, `_`, and `-` pass through; every other
/// character (including `/`, the branch-namespace separator) becomes
/// `-`. Distinct branch names can collide after sanitization, which is
/// acceptable for a read-only view materialized per branch on demand.
fn sanitize_branch_component(branch: &str) -> String {
    branch
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Directory-name prefix for a read-view worktree (see
/// [`read_worktree_path`]): `read-<digest>`. [`live_read_view_digests`]
/// strips this prefix back off to recover each live view's digest.
const READ_VIEW_DIR_PREFIX: &str = "read-";

/// Stable digest identifying a `(owner_key, branch)` read view: FNV-1a/64
/// over `owner_key`, a domain-separator byte, and `branch`, formatted as
/// 16 lowercase hex digits.
///
/// A fixed algorithm — *not* std's `DefaultHasher`, whose output is
/// explicitly not stable across toolchains — so a given `(owner_key,
/// branch)` maps to the same digest across rebuilds; otherwise a compiler
/// bump would re-key every read view and orphan the existing worktrees.
///
/// The digest is also what keys the view's own retention lease namespace
/// ([`read_view_lease_namespace`]): being pure hex, it can never contain a
/// character git refuses in a ref-path component, so a lease write can
/// never fail because of what a caller happened to put in `owner_key`.
fn read_view_digest(owner_key: &str, branch: &str) -> String {
    const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut h = FNV_OFFSET;
    // Domain separator (0u8) so ("a", "bc") and ("ab", "c") never collide.
    let sep = [0u8];
    for &b in owner_key
        .as_bytes()
        .iter()
        .chain(sep.iter())
        .chain(branch.as_bytes())
    {
        h ^= u64::from(b);
        h = h.wrapping_mul(FNV_PRIME);
    }
    format!("{h:016x}")
}

/// Per-reader, collision-free read-view worktree path:
/// `<repo_dir>/read-<digest>/`, where `<digest>` is [`read_view_digest`]'s
/// stable hash of `owner_key` and `branch`.
///
/// G9: keying on a caller-supplied `owner_key` (e.g.
/// project+instance) rather than only the branch name keeps concurrent
/// managers from racing a hard-reset on one shared branch-named
/// worktree, and the digest sidesteps the lossy
/// [`sanitize_branch_component`] mapping that could otherwise serve the
/// wrong tree for two distinct branches that sanitize alike.
fn read_worktree_path(repo_dir: &Path, owner_key: &str, branch: &str) -> PathBuf {
    repo_dir.join(format!(
        "{READ_VIEW_DIR_PREFIX}{}",
        read_view_digest(owner_key, branch)
    ))
}

/// The retention-lease namespace a read view's own checkout anchors under:
/// `readview/<digest>`, keyed by the same [`read_view_digest`] that names
/// the view's worktree directory ([`read_worktree_path`]) rather than by
/// raw `owner_key` — so [`RepoPool::prune_read_views`] can recover a
/// pruned view's lease namespace straight from the worktree path git
/// reports as stale, with no separate owner registry to keep in sync.
fn read_view_lease_namespace(owner_key: &str, branch: &str) -> String {
    read_view_lease_namespace_for_digest(&read_view_digest(owner_key, branch))
}

/// [`read_view_lease_namespace`] for a digest already in hand, so
/// callers that don't have the original `(owner_key, branch)` pair still
/// spell the `readview/<digest>` namespace the same one way.
fn read_view_lease_namespace_for_digest(digest: &str) -> String {
    format!("{READ_VIEW_LEASE_NAMESPACE}/{digest}")
}

/// The top-level retain namespace every read view's lease lives under
/// (`readview/<digest>`; see [`read_view_lease_namespace`]).
const READ_VIEW_LEASE_NAMESPACE: &str = "readview";

/// Refuse a caller namespace inside the one read views reserve for their
/// own leases ([`READ_VIEW_LEASE_NAMESPACE`]): a caller's drop there would
/// delete live views' leases, and a caller ref there could be swept as a
/// stale lease. Checked by the public namespace operations only; the
/// read-view code itself writes and drops leases there directly.
fn check_caller_namespace(namespace: &str) -> Result<(), CloneError> {
    if namespace.split('/').next() == Some(READ_VIEW_LEASE_NAMESPACE) {
        return Err(CloneError::Other(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "namespace {namespace:?} is inside {READ_VIEW_LEASE_NAMESPACE:?}, which is \
                 reserved for read views' own leases; choose another top-level namespace"
            ),
        )));
    }
    Ok(())
}

/// Anchor commit file: `<repo_dir>/anchor`. Holds the commit every
/// released clone must contain.
fn anchor_path(repo_dir: &Path) -> PathBuf {
    repo_dir.join("anchor")
}

/// Lock file: `<repo_dir>/lock`. flock target for serializing mutators.
fn lock_path(repo_dir: &Path) -> PathBuf {
    repo_dir.join("lock")
}

/// Retain-namespace lock file: `<repo_dir>/retained.lock`. flock target
/// that serializes operations on retain namespaces — [`retain_commits`],
/// [`retain_borrowed`], [`drop_retained_refs`] and a read view's lease
/// replacement. Some of these read a namespace's refs and then write based
/// on what they read (a drop lists and deletes; a lease swap deletes the
/// old lease and creates the new one), and git's per-ref transactions keep
/// each write atomic but cannot order a ref added between the read and the
/// write. The merged ledger ([`record_merged`]) does not take it: ledger
/// entries are named by their own sha, written once and never dropped, so
/// no namespace operation can observe or remove them.
///
/// Deliberately distinct from [`lock_path`]: retain operations run
/// *without* the pool lock so they can overlap [`allocate`]'s lock-free
/// finishing phase. Where both are held, the pool lock is taken first
/// (see [`PoolLock`]).
fn retain_lock_path(repo_dir: &Path) -> PathBuf {
    repo_dir.join("retained.lock")
}

/// RAII exclusive `flock(2)` lock on a single lock file.
///
/// The pool variant ([`PoolLock::acquire`]) is taken by [`allocate`],
/// [`release`], and [`clean_clones`] to serialize their scan-and-rename
/// work; the retain variant ([`PoolLock::acquire_retain`]) serializes
/// operations on retain namespaces. They lock different files. When both
/// are held — only [`RepoPool::prune_read_views`] does — the pool lock is
/// taken first; nothing takes the pool lock while holding the retain lock,
/// so the pair cannot deadlock. Advisory locking — same-host only,
/// not NFS-safe. Released automatically on drop (including process
/// death, since it's tied to the underlying file descriptor).
struct PoolLock {
    file: File,
}

impl PoolLock {
    /// Acquire the pool lock for `repo_dir`. Blocks until available.
    /// Creates the directory and `lock` file if needed.
    fn acquire(repo_dir: &Path) -> io::Result<Self> {
        debug!(
            target: "clone_pool::lock",
            repo_dir = %repo_dir.display(),
            "PoolLock: acquiring flock"
        );
        std::fs::create_dir_all(repo_dir)?;
        let lock = Self::acquire_file(&lock_path(repo_dir), "pool")?;
        debug!(target: "clone_pool::lock", "PoolLock: flock acquired");
        Ok(lock)
    }

    /// Acquire the retain-repo lock for `repo_dir`. Blocks until
    /// available. Creates the directory and `retained.lock` file if
    /// needed. Held only across local structural mutations of the
    /// retain repo — never across network I/O.
    fn acquire_retain(repo_dir: &Path) -> io::Result<Self> {
        debug!(
            target: "clone_pool::lock",
            repo_dir = %repo_dir.display(),
            "PoolLock: acquiring retain flock"
        );
        std::fs::create_dir_all(repo_dir)?;
        let lock = Self::acquire_file(&retain_lock_path(repo_dir), "retain")?;
        debug!(target: "clone_pool::lock", "PoolLock: retain flock acquired");
        Ok(lock)
    }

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

    /// Open (creating if needed) `lock_file` and take an exclusive
    /// advisory `flock`, blocking until granted. Emits a `warn!` if the
    /// blocking `flock(2)` call takes longer than the warn-threshold so
    /// an operator scanning the log can spot a stuck lock.
    fn acquire_file(lock_file: &Path, lock_type: &str) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_file)?;
        // `flock(LOCK_EX)` blocks indefinitely; we can't time it from the
        // outside without spawning a thread. Monotonic-clock around the
        // call so a slow lock acquisition leaves a visible breadcrumb
        // after the fact rather than disappearing into a silent park.
        let start = std::time::Instant::now();
        // SAFETY: `file` owns the fd for the call's duration.
        let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if ret != 0 {
            let err = io::Error::last_os_error();
            warn!(
                target: "clone_pool::lock",
                lock_type,
                lock_file = %lock_file.display(),
                error = %err,
                "PoolLock: flock failed"
            );
            return Err(err);
        }
        let elapsed = start.elapsed();
        let elapsed_ms = elapsed.as_millis() as u64;
        // Graduated reporting: a sub-second grab is routine (debug), a
        // multi-second wait means real contention (info), and the
        // existing slow-path threshold stays a warn so an operator
        // scanning for stuck locks still sees it.
        if elapsed.as_secs() >= 5 {
            warn!(
                target: "clone_pool::lock",
                lock_type,
                lock_file = %lock_file.display(),
                elapsed_ms,
                elapsed_secs = elapsed.as_secs(),
                "PoolLock: flock acquisition was slow"
            );
        } else if elapsed.as_secs() >= 1 {
            info!(
                target: "clone_pool::lock",
                lock_type,
                lock_file = %lock_file.display(),
                elapsed_ms,
                "PoolLock: flock acquired after contention"
            );
        } else {
            debug!(
                target: "clone_pool::lock",
                lock_type,
                lock_file = %lock_file.display(),
                elapsed_ms,
                "PoolLock: flock acquired"
            );
        }
        Ok(Self { file })
    }

    /// Access the locked file for reading/writing its contents.
    fn file(&mut self) -> &mut File {
        &mut self.file
    }
}

/// True iff a git working tree has zero modifications (tracked or untracked).
fn is_clean(dir: &Path) -> io::Result<bool> {
    let output = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(dir)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git status in {} failed: {}",
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout.is_empty())
}

/// First word of `args` — the git subcommand — used as the `operation`
/// field on subprocess timing events so a trace can be filtered by git
/// op (`fetch`, `clone`, `ls_remote`, …) without parsing the full arg
/// vector. Sub-subcommands like `ls-remote` are normalized to
/// underscore form for a stable field vocabulary.
fn git_operation(args: &[&str]) -> &'static str {
    match args.first().copied() {
        Some("fetch") => "fetch",
        Some("clone") => "clone",
        Some("ls-remote") => "ls_remote",
        Some("push") => "push",
        Some("rev-parse") => "rev_parse",
        Some("merge-base") => "merge_base",
        Some("status") => "status",
        Some("config") => "config",
        Some("for-each-ref") => "for_each_ref",
        Some("update-ref") => "update_ref",
        Some("branch") => "branch",
        Some("reset") => "reset",
        Some("clean") => "clean",
        Some("checkout") => "checkout",
        Some("init") => "init",
        Some("fsck") => "fsck",
        Some("worktree") => "worktree",
        _ => "git",
    }
}

/// A short, single-line excerpt of subprocess stderr suitable for a log
/// field — last non-empty line, truncated — so a failing git op leaves a
/// human-readable cause in the trace without dumping the full (possibly
/// large) stderr stream.
fn stderr_excerpt(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let line = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if line.chars().count() > 200 {
        let truncated: String = line.chars().take(200).collect();
        format!("{truncated}…")
    } else {
        line.to_string()
    }
}

/// Run a prepared `git` [`Command`], measure wall-clock duration, and emit
/// the standard `clone_pool::git` subprocess timing event — `debug!` on a
/// zero exit, `warn!` (with a `stderr` excerpt) on any non-zero exit — then
/// hand the raw [`Output`] back to the caller for its own error mapping.
///
/// This is the single place the subprocess timing/outcome breadcrumb is
/// produced, so every git call site shares one field vocabulary
/// (`operation`, `exit_code`, `elapsed_ms`, and `dir` when one applies)
/// and one failed subprocess produces exactly one warn at this layer.
/// `operation` is the [`git_operation`] label; `dir` is the working
/// directory to record (`None` for remote-only ops like `clone` and
/// `ls-remote` that run without `current_dir`).
fn run_git_logged(
    cmd: &mut Command,
    operation: &'static str,
    dir: Option<&Path>,
) -> io::Result<std::process::Output> {
    let start = std::time::Instant::now();
    let output = cmd.output()?;
    let elapsed_ms = start.elapsed().as_millis() as u64;
    let dir_field = dir.map(|d| d.display().to_string());
    if !output.status.success() {
        warn!(
            target: "clone_pool::git",
            operation,
            exit_code = output.status.code().unwrap_or(-1),
            elapsed_ms,
            dir = dir_field.as_deref(),
            stderr = %stderr_excerpt(&output.stderr),
            "git subprocess exited non-zero"
        );
    } else {
        debug!(
            target: "clone_pool::git",
            operation,
            exit_code = 0,
            elapsed_ms,
            dir = dir_field.as_deref(),
            "git subprocess completed"
        );
    }
    Ok(output)
}

fn run_git(dir: &Path, args: &[&str]) -> io::Result<()> {
    let operation = git_operation(args);
    let output = run_git_logged(
        Command::new("git").args(args).current_dir(dir),
        operation,
        Some(dir),
    )?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git {:?} in {} failed: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(())
}

fn git_output(dir: &Path, args: &[&str]) -> io::Result<String> {
    let operation = git_operation(args);
    let output = run_git_logged(
        Command::new("git").args(args).current_dir(dir),
        operation,
        Some(dir),
    )?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git {:?} in {} failed: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Read the pool source repo's `origin` remote URL. Used by the push
/// primitives so the pool knows where upstream lives without callers
/// passing it.
fn template_origin_url(repo_dir: &Path) -> io::Result<String> {
    let source = source_repo(repo_dir);
    git_output(&source, &["config", "--get", "remote.origin.url"]).map_err(|e| {
        io::Error::other(format!(
            "pool source {} has no origin remote: {e}",
            source.display()
        ))
    })
}

/// One parsed line of `git push --porcelain` per-ref output.
///
/// Porcelain emits one line per ref with the form
/// `<flag>\t<from>:<to>\t<summary>[ (<reason>)]` where `<flag>` is one of
/// space (regular fast-forward), `+` (forced update), `-` (deletion),
/// `*` (new ref), `!` (rejected), `=` (up to date). `<reason>` — only
/// present on rejection or some forced updates — is a stable code like
/// `stale info`, `non-fast-forward`, `fetch first`, `remote rejected`.
///
/// The variants reflect what callers actually classify against. Header
/// (`To <url>`) and trailer (`Done`) lines parse as `None`.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PushPorcelainStatus {
    /// Ref was rejected. `reason` is the contents of `(...)` if present.
    Rejected { reason: Option<String> },
    /// Ref was updated successfully (fast-forward, forced, new, or
    /// deleted). Carried for completeness; current callers only need
    /// the rejection branch but parsing both keeps the helper honest.
    Updated,
    /// Ref was already up to date — no transfer happened.
    UpToDate,
}

/// Classification of a `git push --porcelain` rejection that drives
/// `push_retained_to_upstream`'s `PushOutcome` mapping.
///
/// Distilled from the full porcelain output rather than passed line-by-
/// line so the classifier is a pure function of the stdout string and
/// can be unit-tested with crafted inputs (real `git push` failure
/// modes that the production callsite traverses — `stale info`,
/// `non-fast-forward`, `fetch first`, server-side rejections — are
/// hard to provoke deterministically through git itself).
#[derive(Debug, Clone, PartialEq, Eq)]
enum PushFailureClass {
    /// `--force-with-lease` rejected with `(stale info)`. Caller
    /// should re-preflight and retry.
    LeaseStale,
    /// Push rejected as non-fast-forward (`(non-fast-forward)` or the
    /// server-side equivalent `(fetch first)`).
    NotFastForward,
    /// A rejection line was found but the reason isn't one we
    /// classify. `reason` is the contents of `(...)` for diagnostics
    /// (`None` if no reason was attached).
    OtherRejection { reason: Option<String> },
    /// No rejection line at all — git failed for a reason that didn't
    /// produce a per-ref status (transport error, auth, etc.). The
    /// caller falls back to stderr for the operator message.
    NoRejection,
}

/// Classify `git push --porcelain` stdout. Iterates the per-ref status
/// lines and returns the first rejection found, mapped to the variants
/// `push_retained_to_upstream` knows how to convert into a
/// `PushOutcome`. Pure function — no I/O.
fn classify_push_porcelain(stdout: &str) -> PushFailureClass {
    for line in stdout.lines() {
        let Some(PushPorcelainStatus::Rejected { reason }) = parse_push_porcelain_line(line) else {
            continue;
        };
        return match reason.as_deref() {
            Some("stale info") => PushFailureClass::LeaseStale,
            Some("non-fast-forward") | Some("fetch first") => PushFailureClass::NotFastForward,
            _ => PushFailureClass::OtherRejection { reason },
        };
    }
    PushFailureClass::NoRejection
}

/// Parse a single `git push --porcelain` output line.
///
/// Returns `None` for non-ref lines (the header `To <url>`, the
/// trailing `Done`, blank lines, and anything else that doesn't begin
/// with a recognized flag). Returns `Some(_)` for any per-ref line so
/// callers can iterate `lines().filter_map(parse_push_porcelain_line)`.
///
/// Robust to either tab or space as the field separator — git's
/// porcelain documentation specifies tabs, but defensively allowing
/// either guards against accidental TTY-mode contamination.
fn parse_push_porcelain_line(line: &str) -> Option<PushPorcelainStatus> {
    // Lines must start with one of the documented flag characters
    // followed by a separator. Anything else (e.g. `To <url>`, `Done`,
    // empty) is not a per-ref status line.
    let mut chars = line.chars();
    let flag = chars.next()?;
    let sep = chars.next()?;
    if !matches!(sep, '\t' | ' ') {
        return None;
    }
    // Extract the reason from the trailing `(...)`, if any. Per-ref
    // lines that carry a reason place it at the end of the line.
    let reason = line
        .rsplit_once('(')
        .and_then(|(_, rest)| rest.strip_suffix(')'))
        .map(|s| s.trim().to_string());
    match flag {
        '!' => Some(PushPorcelainStatus::Rejected { reason }),
        '=' => Some(PushPorcelainStatus::UpToDate),
        ' ' | '+' | '-' | '*' => Some(PushPorcelainStatus::Updated),
        _ => None,
    }
}

/// `git ls-remote <upstream_url> refs/heads/<branch>` — read upstream's
/// current SHA for `branch`. Returns `None` when the branch does not
/// exist upstream (ls-remote succeeds with empty stdout).
fn ls_remote_branch(upstream_url: &str, branch: &str) -> io::Result<Option<String>> {
    let refname = format!("refs/heads/{branch}");
    let output = run_git_logged(
        Command::new("git").args(["ls-remote", upstream_url, &refname]),
        "ls_remote",
        None,
    )?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git ls-remote {upstream_url} {refname} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first_line = stdout.lines().next().unwrap_or("").trim();
    if first_line.is_empty() {
        return Ok(None);
    }
    // ls-remote line: "<sha>\t<refname>"
    let sha = first_line
        .split('\t')
        .next()
        .ok_or_else(|| io::Error::other("malformed ls-remote output"))?;
    Ok(Some(sha.to_string()))
}

/// The branch `upstream_url`'s `HEAD` names — its default branch — read
/// with `git ls-remote --symref`. A source whose `HEAD` names no branch (an
/// empty repository, say) is `UnresolvableRef`: no retry can conjure a
/// default branch, and the fix is for the caller to name one.
fn default_branch(upstream_url: &str) -> Result<String, CloneError> {
    let output = run_git_logged(
        Command::new("git").args(["ls-remote", "--symref", upstream_url, "HEAD"]),
        "ls_remote",
        None,
    )?;
    if !output.status.success() {
        return Err(CloneError::Other(io::Error::other(format!(
            "git ls-remote --symref {upstream_url} HEAD failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))));
    }
    // The symref line for HEAD itself: "ref: refs/heads/<branch>\tHEAD".
    // `ls-remote` tail-matches the pattern, so other `*/HEAD` symrefs (a
    // branch *named* HEAD, say) can be listed too; only `HEAD`'s counts.
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| {
            let (target, name) = line.split_once('\t')?;
            (name == "HEAD")
                .then_some(target)?
                .strip_prefix("ref: refs/heads/")
        })
        .filter(|b| !b.is_empty())
        .map(str::to_string)
        .ok_or_else(|| CloneError::UnresolvableRef {
            refspec: "HEAD".to_string(),
            details: format!(
                "{upstream_url} names no default branch (its HEAD points at no branch, \
                 as in an empty repository). Name the branch to build the pool for."
            ),
        })
}

/// Leading `git` arguments for every fetch into the mirror: land what
/// arrives as one pack, never as loose objects. git writes a pack under a
/// temporary name and renames it only once complete, so an interrupted
/// fetch — a full disk, a killed process — leaves nothing behind. Loose
/// objects are written one at a time, commits first, so the same
/// interruption would leave a commit whose tree or blobs never arrived: a
/// commit the mirror appears to hold but cannot walk.
const PACK_ONLY: [&str; 4] = ["-c", "fetch.unpackLimit=1", "-c", "transfer.unpackLimit=1"];

/// Single-SHA fetch from upstream into `dir` so the ancestry check can
/// reason about a commit that's currently only known upstream. Lands the
/// object as a reachable object in `dir`'s store; creates no branch ref
/// and writes no `FETCH_HEAD`.
fn fetch_sha_into(dir: &Path, upstream_url: &str, sha: &str) -> io::Result<()> {
    // `git fetch <url> <sha>` requires the server to permit fetching
    // arbitrary SHAs (uploadpack.allowAnySHA1InWant or allowReachable).
    // For local-path remotes (the common test fixture) it always works;
    // for remote servers, allowReachableSHA1InWant=true is the default.
    //
    // `--no-write-fetch-head`: a by-explicit-sha object-materialization fetch.
    // Callers resolve the object by its known sha, never via FETCH_HEAD, so
    // suppressing the FETCH_HEAD write keeps this (often lock-free) fetch from
    // racing any concurrent writer in the same repo that reads or writes
    // FETCH_HEAD.
    quarantined_fetch(
        dir,
        &["--no-tags", "--no-write-fetch-head", upstream_url, sha],
        &[sha],
    )
}

/// Deepen `source` in place if it is shallow, so a later object transfer
/// out of it carries full ancestry rather than stopping at a shallow
/// boundary — callers never need to run git themselves to make their
/// clone complete first.
///
/// Asks git directly (`git rev-parse --is-shallow-repository`) rather than
/// probing for a `shallow` file by hand: that file can live at different
/// paths depending on whether `source` is bare, non-bare, or a linked
/// worktree, and a non-bare working tree that happens to contain an
/// unrelated file or directory literally named `shallow` would otherwise
/// false-positive.
///
/// Errors if `source` is shallow and cannot be deepened (e.g. it has no
/// reachable `origin`), or is *still* shallow after deepening: a successful
/// `fetch --unshallow` only completes `source` when its own `origin` is
/// complete, and a shallow origin leaves it bounded by that origin's own
/// boundary. Proceeding in either case would silently hand a later import
/// a partial history, which is exactly what this function exists to
/// prevent.
///
/// This performs a full-history fetch against `source`'s own `origin`
/// when `source` is shallow, so callers must run it *before* taking any
/// lock that must never be held across network I/O.
fn ensure_source_complete(source: &Path) -> io::Result<()> {
    let is_shallow = git_output(source, &["rev-parse", "--is-shallow-repository"])?;
    if is_shallow.trim() != "true" {
        return Ok(());
    }
    run_git(source, &["fetch", "--unshallow", "--no-tags", "origin"]).map_err(|e| {
        io::Error::other(format!(
            "{source:?} is shallow and could not be deepened via its origin remote, \
             so it cannot be imported completely: {e}"
        ))
    })?;
    let still_shallow = git_output(source, &["rev-parse", "--is-shallow-repository"])?;
    if still_shallow.trim() == "true" {
        return Err(io::Error::other(format!(
            "{source:?} is still shallow after deepening via its origin remote — that \
             origin is itself shallow — so it cannot be imported completely"
        )));
    }
    Ok(())
}

/// Bring `sha` and its full ancestry from `source` into `mirror` — or, if
/// `source` cannot supply all of it, nothing at all.
///
/// Callers arrange for `source` to be complete first (see
/// [`ensure_source_complete`]), but a source can be incomplete in ways no
/// shallow probe sees, and a fetch of a bare sha updates no ref, so git's
/// own connectivity check does not run. So the fetch goes through
/// [`quarantined_fetch`] with verification: the history is walked in the
/// quarantine, and a refused import leaves nothing behind.
///
/// That keeps the mirror's invariant: every object in it arrived with its
/// whole history, so a sha the mirror holds is complete. It rests on:
///
/// - Every fetch clone-pool makes into the mirror going through
///   [`quarantined_fetch`], which lands nothing partially and walks every
///   fetched history — from callers' clones and from origin alike, since an
///   origin can be complete on one branch and shallow on another. The one
///   exception is the mirror's first fetch, into a directory no one can see
///   until it is published, which git checks for connectivity itself.
/// - Nothing else writing into the store. Read views and tip worktrees are
///   worktrees of the mirror and share it; they are read-only, and a caller
///   who fetched inside one would bypass the quarantine.
fn import_sha(mirror: &Path, source: &Path, sha: &str) -> io::Result<()> {
    let source_str = source
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 source path"))?;
    quarantined_fetch(
        mirror,
        &["--no-tags", "--no-write-fetch-head", source_str, sha],
        &[sha],
    )
    .map_err(|e| {
        io::Error::other(format!(
            "importing {sha} from {source:?} failed, and nothing was imported: {e}"
        ))
    })
}

/// `objects` as one entry of `GIT_ALTERNATE_OBJECT_DIRECTORIES`: that
/// variable is a `:`-separated list, so the path is written in git's
/// C-style double quotes, which git reads back as a single entry whatever
/// it contains.
fn alternates_value(objects: &Path) -> io::Result<String> {
    let path = objects
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 object store path"))?;
    Ok(format!(
        "\"{}\"",
        path.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

/// Run `git fetch <fetch_args>` into `repo` so that nothing reaches its
/// object store until the whole fetch has.
///
/// The fetch lands in a quarantine — a fresh directory under
/// `<common-dir>/clone-pool-incoming/`, outside the object store, with the
/// store as a read-only alternate — as a single pack ([`PACK_ONLY`]). The
/// history of every sha in `verify` — the tips the fetch was for — is then
/// walked (down to anything a ref already reaches, `--not --all`) and must
/// be complete: no source, origin included, is taken to be complete on
/// trust. Callers fetch by those same ids, so what lands is exactly what
/// was walked. Only then do the
/// new objects move into the store, by atomic renames, each pack's index
/// last — the way git's receive-pack quarantines a push. Two things follow:
///
/// - A fetch that fails, is refused, or is killed partway leaves nothing in
///   the store: no commit whose tree or blobs never arrived.
/// - The store never holds a file that is still being written. Fresh
///   clones copy it with hardlinks while other work runs, and a temporary
///   pack or index changing mid-copy fails the clone.
///
/// The quarantine is removed however the call ends; one left by a process
/// that died is swept by the next call ([`sweep_stale_quarantines`]).
fn quarantined_fetch(repo: &Path, fetch_args: &[&str], verify: &[&str]) -> io::Result<()> {
    // Absolute, so the paths handed to git below do not depend on the
    // directory it runs in.
    let repo = &std::path::absolute(repo)?;
    // The shared store and common directory, not the git directory: in a
    // linked worktree the git directory holds no object store of its own.
    // `rev-parse` may print these relative to `repo`.
    let git_path = |args: &[&str]| -> io::Result<PathBuf> {
        let path = PathBuf::from(git_output(repo, args)?);
        Ok(if path.is_absolute() {
            path
        } else {
            repo.join(path)
        })
    };
    let objects = git_path(&["rev-parse", "--git-path", "objects"])?;
    let root = git_path(&["rev-parse", "--git-common-dir"])?.join("clone-pool-incoming");
    std::fs::create_dir_all(&root)?;
    sweep_stale_quarantines(&root);
    let quarantine = Quarantine::create(&root)?;
    let alternates = alternates_value(&objects)?;
    let run = |args: &[&str], operation: &'static str| -> io::Result<()> {
        let out = run_git_logged(
            Command::new("git")
                .args(args)
                .current_dir(repo)
                .env("GIT_OBJECT_DIRECTORY", &quarantine.dir)
                .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &alternates),
            operation,
            Some(repo),
        )?;
        if out.status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "git {args:?} in quarantine for {repo:?} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    };
    let mut args = PACK_ONLY.to_vec();
    args.push("fetch");
    args.extend_from_slice(fetch_args);
    run(&args, "fetch")?;
    let mut walk = vec!["rev-list", "--objects", "--quiet"];
    walk.extend_from_slice(verify);
    walk.extend(["--not", "--all"]);
    run(&walk, "rev_list").map_err(|e| {
        io::Error::other(format!(
            "the history fetched for {verify:?} is incomplete, so nothing was landed: {e}"
        ))
    })?;
    migrate_quarantined_objects(&quarantine.dir, &objects)
}

/// A quarantine directory owned by this process: its `owner.lock` is held
/// with `flock` for as long as the value lives, and the directory is
/// removed when it is dropped. The lock lets [`sweep_stale_quarantines`]
/// tell a quarantine still in use from one whose owner died.
struct Quarantine {
    dir: PathBuf,
    _owner: File,
}

impl Quarantine {
    /// Create one under `root`. The lock file is created under a temporary
    /// name, locked, and only then renamed to `owner.lock` — a lock belongs
    /// to the file, which a rename keeps — so every `owner.lock` a sweep can
    /// find is locked from the moment it appears.
    fn create(root: &Path) -> io::Result<Self> {
        let dir = root.join(unique_suffix());
        std::fs::create_dir_all(dir.join("pack"))?;
        let quarantine = |dir: &Path| -> io::Result<File> {
            let staging = dir.join("owner.lock.tmp");
            let owner = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&staging)?;
            // SAFETY: flock on a file descriptor this function owns.
            if unsafe { libc::flock(owner.as_raw_fd(), libc::LOCK_EX) } != 0 {
                return Err(io::Error::last_os_error());
            }
            std::fs::rename(&staging, dir.join("owner.lock"))?;
            Ok(owner)
        };
        match quarantine(&dir) {
            Ok(owner) => Ok(Self { dir, _owner: owner }),
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                Err(e)
            }
        }
    }
}

impl Drop for Quarantine {
    fn drop(&mut self) {
        remove_quarantine(&self.dir);
    }
}

/// Remove a quarantine directory with its `owner.lock` last: a crash
/// partway through then leaves the lock in place, so the remains are still
/// a quarantine the next sweep can reclaim rather than an unmarked
/// directory no sweep will touch.
fn remove_quarantine(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if entry.file_name() == "owner.lock" {
                continue;
            }
            if path.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    let _ = std::fs::remove_file(dir.join("owner.lock"));
    let _ = std::fs::remove_dir(dir);
}

#[cfg(test)]
impl Quarantine {
    /// The directory and the lock-holding handle, without removing the
    /// directory — as a crashed owner leaves it.
    fn into_parts(self) -> (PathBuf, File) {
        let me = std::mem::ManuallyDrop::new(self);
        // SAFETY: `me` is never dropped, so each field is read exactly once.
        unsafe { (std::ptr::read(&me.dir), std::ptr::read(&me._owner)) }
    }
}

/// Remove every quarantine under `root` whose owner is gone: its
/// `owner.lock` can be locked, so no live process holds it. An `owner.lock`
/// is locked from the moment it appears (see [`Quarantine::create`]), so a
/// live quarantine is never mistaken for a dead one; one with no
/// `owner.lock` yet is left alone. Best-effort — a quarantine is invisible
/// to git, so one left behind costs disk only.
fn sweep_stale_quarantines(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let dir = entry.path();
        let Ok(owner) = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join("owner.lock"))
        else {
            continue;
        };
        // SAFETY: flock on a file descriptor this function owns.
        if unsafe { libc::flock(owner.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            remove_quarantine(&dir);
        }
    }
}

/// Move every object a quarantine received into `objects`: packs (each
/// `.idx` last, since git discovers a pack by its index) and any loose
/// objects. Each move is [`move_no_replace`], so a file already in the
/// store — same name, therefore same content — is never swapped for a new
/// inode that a concurrent hardlink copy of the store would reject.
fn migrate_quarantined_objects(incoming: &Path, objects: &Path) -> io::Result<()> {
    let mut pack_files: Vec<PathBuf> = std::fs::read_dir(incoming.join("pack"))?
        .map(|e| e.map(|e| e.path()))
        .collect::<io::Result<_>>()?;
    pack_files.sort_by_key(|p| p.extension().is_some_and(|x| x == "idx"));
    let pack_dir = objects.join("pack");
    std::fs::create_dir_all(&pack_dir)?;
    for from in pack_files {
        if let Some(name) = from.file_name() {
            move_no_replace(&from, &pack_dir.join(name))?;
        }
    }
    for entry in std::fs::read_dir(incoming)? {
        let entry = entry?;
        let fan = entry.file_name();
        let fan = fan.to_string_lossy();
        if fan.len() != 2 || !fan.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let dest = objects.join(&*fan);
        std::fs::create_dir_all(&dest)?;
        for obj in std::fs::read_dir(entry.path())? {
            let obj = obj?;
            move_no_replace(&obj.path(), &dest.join(obj.file_name()))?;
        }
    }
    Ok(())
}

/// Move `from` to `to` unless `to` already exists, never replacing it: a
/// hard link (which fails if `to` exists) and then removal of `from`. A
/// `to` that already exists is taken as done — object and pack names follow
/// their content. A plain rename would atomically swap an existing `to` for
/// a new inode, and a concurrent clone that had just hardlinked the old one
/// would then fail its "hardlink different from source" check.
///
/// On a filesystem without hard links this falls back to a rename of a
/// target that does not yet exist. The replace race returns there, but so
/// does its only victim's immunity: without hard links, `git clone --local`
/// copies the store instead of linking it, and a copy cannot be invalidated
/// by a later replace.
fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::hard_link(from, to) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
            ) =>
        {
            if !to.exists() {
                return std::fs::rename(from, to);
            }
        }
        Err(e) => return Err(e),
    }
    std::fs::remove_file(from)
}

/// A name no other call in any process will pick: pid, time, and a
/// per-process counter.
fn unique_suffix() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!(
        "{}-{nanos}-{}",
        std::process::id(),
        NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

/// `git merge-base --is-ancestor` in `dir`. Returns `true` if `ancestor`
/// is an ancestor of `descendant`. Both must be reachable in `dir`.
fn is_ancestor_in(dir: &Path, ancestor: &str, descendant: &str) -> io::Result<bool> {
    let status = Command::new("git")
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .current_dir(dir)
        .status()?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        Some(c) => Err(io::Error::other(format!(
            "git merge-base --is-ancestor in {} exited {c}",
            dir.display()
        ))),
        None => Err(io::Error::other(format!(
            "git merge-base --is-ancestor in {} terminated by signal",
            dir.display()
        ))),
    }
}

/// Check if a commit exists in a repo.
///
/// Shells out to `git cat-file -e <commit>`. Exit semantics:
/// - exit 0 → `Ok(true)` (commit is present)
/// - exit 1 → `Ok(false)` (commit is genuinely absent from the object DB)
/// - any other non-success exit (e.g., not a git repo, permissions, signal) →
///   `Err(io::Error)` so callers can distinguish "absent" from "the probe
///   itself failed".
/// - fork/exec failure → `Err(io::Error)` via the `?` on `Command::output`.
///
/// Callers that intentionally want best-effort "treat any failure as absent"
/// semantics may apply `.unwrap_or(false)`; callers that need the retention
/// contract to fail loudly on a transient probe failure should use `?`.
fn has_commit(dir: &Path, commit: impl AsRef<str>) -> io::Result<bool> {
    let commit = commit.as_ref();
    let output = Command::new("git")
        .args(["cat-file", "-e", commit])
        .current_dir(dir)
        .output()?;
    if output.status.success() {
        return Ok(true);
    }
    // `git cat-file -e` exits 1 for "object does not exist" — that's a
    // genuine absence, not a probe failure. Anything else (typically 128 for
    // "not a git repository", or a signal) is an environmental error we
    // refuse to silently collapse into "absent".
    if output.status.code() == Some(1) {
        return Ok(false);
    }
    let err = io::Error::other(format!(
        "git cat-file -e {commit} in {} failed: status={:?} stderr={}",
        dir.display(),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    ));
    warn!(
        target: "clone_pool::has_commit",
        dir = %dir.display(),
        commit = %commit,
        error = %err,
        "has_commit: probe failed (not exit-1)"
    );
    Err(err)
}

/// A `git` command for a probe that reads git's stderr as a signal (see
/// [`list_refs`]): every `GIT_TRACE*` variable is removed from its
/// environment and trace2 is switched off even where git's config switches
/// it on, since tracing writes to stderr and would otherwise make an
/// operator's `GIT_TRACE=1` look like an unreadable ref.
fn git_untraced() -> Command {
    let mut cmd = Command::new("git");
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_TRACE") {
            cmd.env_remove(key);
        }
    }
    // Trace2 can also be switched on in git's config (`trace2.normalTarget`
    // and friends); these variables override the config and turn it off.
    for key in ["GIT_TRACE2", "GIT_TRACE2_EVENT", "GIT_TRACE2_PERF"] {
        cmd.env(key, "0");
    }
    cmd
}

/// `git for-each-ref --format=<format> <prefix>` in `dir`, as one trimmed
/// line per ref.
///
/// A listing that git could not complete is an error, not a shorter list.
/// `for-each-ref` skips a ref it cannot read (a corrupt loose ref file, say)
/// with a warning on stderr and still exits 0, so an exit-code check alone
/// would hand callers a listing silently missing that ref — and a drop would
/// then report success over a ref it never deleted, or a probe report "not
/// held" for a sha a broken ref still names. Any stderr output therefore
/// fails the listing; its presence, not its wording, is what is checked, so
/// this does not depend on git's locale or message text. It runs with git's
/// tracing switched off ([`git_untraced`]), whose output would otherwise
/// land on the same stderr.
fn list_refs(dir: &Path, format: &str, prefix: &str) -> io::Result<Vec<String>> {
    let out = git_untraced()
        .args(["for-each-ref", &format!("--format={format}"), prefix])
        .current_dir(dir)
        .output()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() || !stderr.trim().is_empty() {
        return Err(io::Error::other(format!(
            "git for-each-ref {prefix} in {dir:?} did not list every ref: status={:?} \
             stderr={}",
            out.status,
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

/// Whether a ref under `prefix` in `dir` points directly at `sha`.
///
/// Retention is recorded by a ref *at* the sha (see [`refname::wip_ref`] and
/// [`refname::merged_ref`]), so this is the question retention can answer.
/// It lists every ref under `prefix` and compares each one's object name
/// against `sha` rather than walking any ref's history, so its cost is
/// proportional to the number of refs under `prefix` — not to the number of
/// commits any of them reach. Use it only for a namespace that stays
/// kept small (e.g. [`refname::WIP_PREFIX`], which holds only what callers
/// have retained and not yet dropped); a namespace
/// that grows without bound (e.g. [`refname::MERGED_PREFIX`], which never
/// prunes) needs the exact-name lookup [`ref_exists_at`] instead. `prefix`
/// is matched by `for-each-ref` as a literal ref-path prefix (a trailing
/// slash means "everything under this namespace").
///
/// Only a clean miss is `Ok(false)`. A probe that could not run — bad repo
/// config, an unreadable repo, a killed subprocess — returns `Err`, because
/// "we could not tell" must stay distinguishable from "it is gone": a
/// caller deciding whether work was lost needs to tell a permanent miss
/// from a retry.
fn ref_exists_for(dir: &Path, sha: &str, prefix: &str) -> io::Result<bool> {
    Ok(list_refs(dir, "%(objectname)", prefix)?
        .iter()
        .any(|l| l == sha))
}

/// Whether `refname` — a fully-specified ref path, such as one built by
/// [`refname::merged_ref`] or [`refname::wip_ref`] — exists in `dir`.
///
/// Unlike [`ref_exists_for`], this names the one ref it is asking about
/// instead of listing a namespace: a direct lookup whose cost does not grow
/// with the number of refs anywhere in `dir`, so it is the right primitive
/// for an unbounded namespace like the merged ledger.
///
/// `git rev-parse --verify --quiet` exits `1` silently for "no such ref" —
/// the same exit-code convention [`has_commit`] relies on for `git cat-file
/// -e` — so that is reported as a clean `Ok(false)`, not an error. It also
/// exits `1` for a ref it cannot read, but warns on stderr; that, and any
/// other exit (bad repo config, an unreadable repo, a killed subprocess), is
/// `Err`, because "we could not tell" must stay distinguishable from "it is
/// gone".
fn ref_exists_at(dir: &Path, refname: &str) -> io::Result<bool> {
    let output = git_untraced()
        .args(["rev-parse", "--verify", "--quiet", refname])
        .current_dir(dir)
        .output()?;
    if output.status.success() {
        return Ok(true);
    }
    // `--quiet` keeps a clean miss silent, so exit 1 with nothing on
    // stderr is "no such ref". Exit 1 *with* stderr is git skipping a ref
    // it could not read ("ignoring broken ref"): the ref may well exist, so
    // that is an error, not a miss.
    if output.status.code() == Some(1) && output.stderr.iter().all(u8::is_ascii_whitespace) {
        return Ok(false);
    }
    Err(io::Error::other(format!(
        "git rev-parse --verify {refname} in {dir:?} failed: status={:?} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

/// Resolve a ref (branch name, tag, `HEAD`, full or abbreviated SHA,
/// etc.) to a commit SHA in `dir`.
///
/// **Resolution order:**
/// 1. Local `git rev-parse --verify <refspec>^{commit}` — succeeds for full
///    SHAs, branches and tags already present in the repo, and `HEAD`. This
///    path works even when no `origin` remote is configured (local-only repos).
/// 2. If local resolution fails, origin is asked what `refspec` names
///    ([`ls_remote_lookup`]: a branch first, then a tag or other advertised
///    ref, annotated tags peeled to their commit), and exactly that oid is
///    fetched and returned. The oid travels in the call itself, never through
///    the repo-wide `FETCH_HEAD`, so a concurrent fetch into the same repo
///    cannot swap another caller's answer in.
/// 3. Still unresolved: the objects are swept in from every branch and tag
///    origin advertises ([`deepen_template_from_origin_refs`]) and local
///    rev-parse is retried once more. This is the step that resolves an
///    **abbreviated** commit id, which is a prefix git can only match against
///    a local object store and can never be sent over the wire.
/// 4. If everything fails, returns a terminal [`CloneError::UnresolvableRef`]
///    naming the ref, listing what was tried, and stating what to supply
///    instead.
///
/// **Staleness note:** for repos with an origin, local refs may be behind the
/// upstream tip — in the mirror, a branch label is set when the branch first
/// lands and never advanced. Where upstream's current tip is needed,
/// [`ensure_branch`] answers it from origin directly rather than through this
/// function.
///
/// Failure modes:
/// - Ref doesn't exist locally *and* origin isn't configured (local-only repo)
///   → terminal `UnresolvableRef` mentioning every attempt.
/// - Ref doesn't exist locally *and* origin, asked, has no such ref or commit
///   → terminal `UnresolvableRef` mentioning every attempt.
/// - Origin configured but unreachable, or the repo unreadable (a malformed
///   config, say) → a retryable `CloneError::Other`: nothing established that
///   the name is absent.
fn resolve_commit(dir: &Path, refspec: &str) -> Result<String, CloneError> {
    // Step 1: try local resolution first.  Works for full SHAs, local branches,
    // tags, HEAD, and any ref already cached locally.  Does not require a
    // network round-trip or an origin remote.
    let local_revparse = git_output(
        dir,
        &["rev-parse", "--verify", &format!("{refspec}^{{commit}}")],
    );
    if let Ok(sha) = local_revparse {
        return Ok(sha);
    }

    // Step 2: ask origin what `refspec` names — a branch, then a tag or
    // other advertised ref (see [`ls_remote_lookup`]) — and fetch exactly
    // that oid. The answer is the oid origin reported, carried in this call
    // rather than read back from `FETCH_HEAD`, which every fetch into this
    // repo overwrites. An origin that is configured but cannot be asked is
    // an error, not a miss: nothing here proves the name absent.
    // Operational failures below say what could not be resolved and that
    // retrying may succeed, rather than passing git's stderr through bare.
    let could_not_ask = |e: io::Error| {
        CloneError::Other(io::Error::new(
            e.kind(),
            format!(
                "cannot resolve {refspec:?} in {}: origin could not be asked, so the \
                 name's absence is not established (retryable): {e}",
                dir.display()
            ),
        ))
    };
    let mut tried = vec!["canonicalized against the local object store (no match)".to_string()];
    match ls_remote_lookup(dir, refspec).map_err(could_not_ask)? {
        Some(oid) => {
            if !has_commit(dir, &oid)? {
                fetch_sha_into(dir, "origin", &oid).map_err(could_not_ask)?;
            }
            return canonicalize_commit(dir, &oid).map_err(CloneError::from);
        }
        None => tried.push(format!(
            "asked origin for a branch or tag named {refspec:?} (none, or no origin \
             remote is configured)"
        )),
    }

    // A full object id can go on a `want` line, so ask origin for it
    // directly: that reaches a commit origin serves only through a ref
    // outside its branches and tags (a pull-request head, say), which the
    // sweep below cannot. A refusal (servers need not allow fetching by id)
    // or any other failure falls through to the sweep, which decides.
    if is_full_object_id(refspec) {
        match fetch_sha_into(dir, "origin", refspec) {
            Ok(()) => {
                if let Some(sha) =
                    probe_commit(dir, refspec).map_err(|e| could_not_confirm(refspec, e))?
                {
                    return Ok(sha);
                }
                tried.push(format!(
                    "fetched {refspec} from origin by id (no commit landed)"
                ));
            }
            Err(e) => tried.push(format!(
                "fetched {refspec} from origin by id (failed: {})",
                stderr_summary(&e.to_string())
            )),
        }
    }

    // Step 3: sweep origin's branches and tags into the local object store
    // and canonicalize once more. An abbreviated commit id lands here every
    // time: step 2 asked origin for a *ref* by that name, which an
    // abbreviation never is, so its miss says nothing about whether the
    // commit exists. With the objects local, `rev-parse` can match the
    // prefix.
    match deepen_template_from_origin_refs(dir).map_err(could_not_ask)? {
        0 => tried.push(
            "swept origin's branches and tags (origin advertises none, or no origin \
             remote is configured)"
                .to_string(),
        ),
        n => {
            if let Some(sha) =
                probe_commit(dir, refspec).map_err(|e| could_not_confirm(refspec, e))?
            {
                return Ok(sha);
            }
            tried.push(format!(
                "fetched the history behind all {n} branches and tags origin \
                 advertises, then re-canonicalized (still no match)"
            ));
        }
    }

    // Everything failed. The diagnostic names the ref, the repo, every step
    // that was tried, and the correction to make.
    Err(unresolvable(dir, refspec, &tried))
}

/// Reset a clone to a clean state at a specific commit, then remove untracked
/// files — but deliberately **keep gitignored ones** (`git clean -fd`, *not*
/// `-fdx`). The gitignored footprint is the project's build cache (`target/`,
/// `node_modules/`, …); preserving it across recycle is the whole point of a
/// warm clone pool, so a reused slot hands the next allocator an incremental
/// build instead of a cold one. Disk is bounded by slot eviction
/// ([`clean_clones`]), not by wiping the cache on every reset.
fn reset_to(dir: &Path, commit: impl AsRef<str>) -> io::Result<()> {
    let commit = commit.as_ref();
    debug!(
        target: "clone_pool::reset_to",
        dir = %dir.display(),
        commit = %commit,
        "reset_to: entry"
    );
    if let Err(e) = run_git(dir, &["checkout", "--detach", commit]) {
        warn!(
            target: "clone_pool::reset_to",
            dir = %dir.display(),
            commit = %commit,
            error = %e,
            "reset_to: checkout failed"
        );
        return Err(e);
    }
    if let Err(e) = run_git(dir, &["reset", "--hard", commit]) {
        warn!(
            target: "clone_pool::reset_to",
            dir = %dir.display(),
            commit = %commit,
            error = %e,
            "reset_to: reset --hard failed"
        );
        return Err(e);
    }
    if let Err(e) = run_git(dir, &["clean", "-fd"]) {
        warn!(
            target: "clone_pool::reset_to",
            dir = %dir.display(),
            error = %e,
            "reset_to: clean -fd failed"
        );
        return Err(e);
    }
    Ok(())
}

/// Local clone from `source` to `dest`.
#[tracing::instrument(
    level = "info",
    name = "clone_local",
    skip(source, dest),
    fields(source = %source.display(), dest = %dest.display())
)]
fn clone_local(source: &Path, dest: &Path) -> io::Result<()> {
    info!(
        target: "clone_pool::clone_local",
        source = %source.display(),
        dest = %dest.display(),
        "clone_local: entry"
    );
    // The single `clone_pool::git` warn/debug breadcrumb (exit code,
    // elapsed_ms, stderr excerpt) is emitted by `run_git_logged`; the
    // surrounding `clone_local` span already carries `source`/`dest`, so a
    // failed clone produces exactly one warn at the git layer.
    let output = run_git_logged(
        Command::new("git").args(["clone"]).arg(source).arg(dest),
        "clone",
        None,
    )?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!("git clone failed: {}", stderr)));
    }
    info!(target: "clone_pool::clone_local", "clone_local: completed");
    Ok(())
}

/// `git init --bare <dest>`. Used by [`build_mirror`] to create the mirror.
fn git_init_bare(dest: &Path) -> io::Result<()> {
    let out = Command::new("git")
        .args(["init", "--bare"])
        .arg(dest)
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "git init --bare {:?} failed: {}",
            dest,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// Resolve `branch` to upstream's current tip and make sure the mirror
/// holds that commit. Returns the tip's SHA.
///
/// The answer always comes from `origin` (`ls-remote`), never from the
/// mirror's own `refs/heads/<branch>`: that label is bookkeeping the pool
/// keeps present but not current, so reading it back after upstream moves
/// would report a stale tip as if it were live. A branch that no longer
/// exists upstream is therefore an error, not its last recorded tip.
///
/// The tip is fetched by sha only when the mirror lacks it, and the label
/// is created at it under a compare-and-swap ([`reftxn::create_ref`]) only
/// when absent. Nothing is carried between those steps in repo-wide state,
/// so two calls racing on *different* branches cannot hand each other's
/// commit to the wrong ref. Takes no lock: callers must not hold the pool
/// or retain lock across this network round-trip.
///
/// The mirror (`<repo_dir>/pool.git/`) must already exist. For first-time
/// mirror creation use [`ensure_pool_mirror`].
fn ensure_branch(repo_dir: &Path, branch: &str) -> Result<String, CloneError> {
    let source = source_repo(repo_dir);
    let upstream_url = template_origin_url(repo_dir)?;
    let oid = ls_remote_branch(&upstream_url, branch)?.ok_or_else(|| {
        unresolvable(
            &source,
            branch,
            &[format!(
                "ls-remote against origin ({upstream_url}) found no refs/heads/{branch}"
            )],
        )
    })?;
    // The mirror is non-shallow by design (it roots the manager read view,
    // which must `git show` arbitrary shas without a shallow boundary), so
    // the tip is fetched at full depth.
    if !has_commit(&source, &oid)? {
        fetch_sha_into(&source, &upstream_url, &oid)?;
    }
    let label = format!("refs/heads/{branch}");
    if !ref_exists_at(&source, &label)? {
        // Losing this race to another writer is fine: the label is
        // bookkeeping, and the answer below is upstream's, not the label's.
        reftxn::create_ref(&source, &label, &oid)?;
    }
    Ok(oid)
}

/// Build the mirror at `dest` (a bare `pool.git`): `git init --bare`,
/// `gc.auto=0` (so a stray repack never prunes objects a live slot or read
/// worktree borrows), an `origin` remote, a **non-shallow** fetch of
/// `branch`, and the branch landed as both `refs/remotes/origin/<branch>`
/// (the tracking ref the pool keeps present-but-not-current) and
/// `refs/heads/<branch>` + `HEAD` (so a local `git clone` of this bare
/// mirror copies the objects and checks out the tip). `dest` must not
/// already exist.
fn build_mirror(dest: &Path, source_url: &str, branch: &str) -> Result<(), CloneError> {
    git_init_bare(dest)?;
    // Disable auto-gc up front — before any object lands — so the mirror is
    // never repacked out from under a borrowing slot or read worktree.
    run_git(dest, &["config", "gc.auto", "0"])?;
    // Nor any other automatic maintenance: it writes working files inside
    // the object store, which fresh clones copy with hardlinks while other
    // work runs, and a file appearing or changing mid-copy fails the clone.
    run_git(dest, &["config", "maintenance.auto", "false"])?;
    run_git(dest, &["remote", "add", "origin", source_url])?;
    // Non-shallow fetch: lands the objects + `refs/remotes/origin/<branch>`
    // via origin's default tracking refspec; the tip is read from that ref,
    // never from `FETCH_HEAD`.
    let mut fetch = PACK_ONLY.to_vec();
    fetch.extend(["fetch", "--no-tags", "origin", branch]);
    run_git(dest, &fetch)?;
    let tip = resolve_commit(dest, &format!("refs/remotes/origin/{branch}"))?;
    run_git(dest, &["update-ref", &format!("refs/heads/{branch}"), &tip])?;
    run_git(
        dest,
        &["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")],
    )?;
    Ok(())
}

/// Refuse a pool directory in clone-pool's legacy two-repo layout — one
/// holding a `template/` checkout or a `retained.git/` retain repo. This
/// version does not read that layout: building a mirror beside it would
/// strand whatever its retain repo holds and leave its `tip-*` worktrees
/// shadowing the mirror's own. Local and cheap, so `init` runs it before
/// anything touches the network.
fn refuse_legacy_layout(repo_dir: &Path) -> Result<(), CloneError> {
    for legacy in ["template", "retained.git"] {
        let path = repo_dir.join(legacy);
        if path.exists() {
            return Err(CloneError::Other(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} is a pool in clone-pool's legacy two-repo layout (found {}), which \
                     this version does not read. Delete {} — discarding anything its \
                     retain repo holds — and run init again to rebuild it.",
                    repo_dir.display(),
                    path.display(),
                    repo_dir.display(),
                ),
            )));
        }
    }
    Ok(())
}

/// Ensure the mirror inside `repo_dir` exists and tracks `branch`,
/// non-shallow: builds `<repo_dir>/pool.git/` (see [`build_mirror`]) if
/// absent. Idempotent — a present mirror just has `branch` ensured.
/// Returns the branch's resolved SHA.
///
/// The mirror is built into a temp dir and atomically renamed into place,
/// so a crash mid-build never leaves a half-formed `pool.git/` that a
/// probe would mistake for a ready pool.
fn ensure_pool_mirror(
    repo_dir: &Path,
    source_url: &str,
    branch: &str,
) -> Result<String, CloneError> {
    let mirror = mirror_dir(repo_dir);
    if !mirror.is_dir() {
        // Serialize under the pool lock: the build-into-tmp + publish rename
        // must not race a concurrent initializer sharing `pool.git.tmp`.
        std::fs::create_dir_all(repo_dir)?;
        let _lock = PoolLock::acquire(repo_dir)?;
        // Re-probe under the lock — a racer may have published the mirror
        // while we waited for it, in which case fall through to the
        // existing-mirror path below, outside the lock.
        if !mirror.is_dir() {
            let tmp = repo_dir.join("pool.git.tmp");
            if tmp.exists() {
                std::fs::remove_dir_all(&tmp)?;
            }
            build_mirror(&tmp, source_url, branch)?;
            std::fs::rename(&tmp, &mirror)?;
            // Local-only: the build just set this branch, and the pool lock
            // is still held, so nothing here may reach for origin.
            return canonicalize_commit(&mirror, branch).map_err(CloneError::from);
        }
    }
    // An existing mirror: report upstream's current tip. `ensure_branch`
    // does network I/O, so it runs with no lock held.
    ensure_branch(repo_dir, branch)
}

/// Read the pool anchor — a commit that every clone allocated from this
/// pool's template must contain. Used by [`release`] to detect a clone that
/// was misrouted to the wrong pool. Returns `None` if no anchor file exists.
///
/// Crate-private: the anchor is internal pool state managed by
/// [`allocate`] and [`release`], both of which hold the pool lock.
/// Exposing read/write externally would make correctness depend on
/// callers following the locking protocol.
fn read_pool_anchor(repo_dir: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(anchor_path(repo_dir)) {
        Ok(s) => Ok(Some(s.trim().to_string())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Set the pool anchor commit. Creates `repo_dir` if missing.
/// Overwrites any existing anchor.
///
/// Crate-private; see [`read_pool_anchor`] for the rationale.
fn write_pool_anchor(repo_dir: &Path, commit: &str) -> io::Result<()> {
    std::fs::create_dir_all(repo_dir)?;
    std::fs::write(anchor_path(repo_dir), commit)
}

/// Outcome of the lock-protected claim phase of [`allocate`]. Tells the
/// (lock-free) finishing phase which slow path it owes.
enum AllocationClaim {
    /// A recycled slot was found, renamed into `dest`, and is ready for
    /// the fetch-and-reset finishing pass ([`prepare_clone`]).
    RecycledSlot,
    /// No recycled slot was available; the allocation record reserves
    /// `dest` and the finishing phase must produce a clone there from
    /// scratch (retain-repo fast path, or full template clone).
    FreshClone,
}

/// Allocate a clone that contains `base_commit`, checked out to that commit.
///
/// Tries recycled clones first. If a recycled clone doesn't have the commit,
/// fetches it from the template (local, fast). Falls back to a fresh clone
/// if no recycled slots exist.
///
/// # Lock scope (C5)
///
/// The per-repo exclusive `flock` is held only for the **claim phase**:
///
/// 1. Anchor read; on first allocate ever, anchor write.
/// 2. Allocation-record write (reserves `dest` against crash-recovery
///    and the parallel [`reclaim_orphans_in`] walker).
/// 3. Slot scan + rename, *or* the decision that no slot exists.
///
/// Everything after that — the [`prepare_clone`] fetch/reset on a
/// recycled slot, or the [`clone_local`] + retain-fetch + reset on the
/// fresh-clone path — runs with the lock dropped. Concurrent allocators
/// serialize on the slot claim but their fetches overlap.
///
/// This is safe because:
///
/// - Once a slot is renamed into `dest`, the slot path is no longer
///   visible to any other allocator's [`take_free_slot`] scan, so the
///   finishing pass on `dest` cannot race a concurrent claim.
/// - For the fresh-clone fallback, `dest` is a caller-supplied path
///   outside the pool's slot namespace and is reserved by the
///   allocation record; no other process touches it.
/// - The retain repo is bare and its writers ([`retain_commits`]) take
///   a *separate* retain lock, not the pool lock, so reading it with or
///   without the pool lock has the same semantics. The read here
///   (`has_commit` + a local fetch from the retain repo) is safe to run
///   concurrently with a retain write: git's object database tolerates
///   concurrent readers and writers, and a missed in-flight object only
///   sends this allocate down the slower fresh-template-clone path.
/// - `reclaim_orphans_in` (which holds the same lock) walks records
///   atomically with respect to the claim phase; it sees a
///   self-consistent record set and decides per record by PID
///   liveness, which is unchanged by our lock-free finishing work.
///
/// # Crash safety
///
/// The allocation record is written *before* materialization, naming
/// `dest` as the destination this process owns. If the process dies
/// anywhere during materialization, a later [`reclaim_orphans_in`] pass
/// finds the record and:
///
/// - If `dest` doesn't exist (record written but clone never started), it
///   drops the record.
/// - If `dest` exists but is half-formed (clone started but not finished),
///   it force-removes the directory and drops the record.
/// - If `dest` is a valid clone, it sanitizes and recycles it as a slot.
///
/// On a fatal materialization error returned from this call, the partial
/// `dest` is cleaned up and the record is removed before returning. That
/// cleanup runs without the pool lock, which is fine: `dest` is solely
/// owned by this process (via the record reservation) and the record
/// file is keyed by `slot_id_for(dest)`, so its removal cannot affect
/// any concurrent allocator's record.
#[tracing::instrument(
    level = "info",
    name = "allocate",
    skip(repo_dir, dest, base_commit),
    fields(
        repo_dir = %repo_dir.display(),
        dest = %dest.display(),
        base_commit = %base_commit.as_ref(),
    )
)]
fn allocate(repo_dir: &Path, dest: &Path, base_commit: impl AsRef<str>) -> Result<(), CloneError> {
    let base_commit = base_commit.as_ref();
    // Slots clone/fetch/resolve from the pool source repo (the mirror).
    // The local variable keeps the name `template` since it threads
    // through the materialize helpers' `template` parameter unchanged.
    let template = source_repo(repo_dir);
    info!(
        target: "clone_pool::allocate",
        repo_dir = %repo_dir.display(),
        dest = %dest.display(),
        base_commit = %base_commit,
        "allocate: entry"
    );

    // ----------------------------------------------------------------
    // Phase 1: lock-protected claim.
    //
    // Establishes the anchor on first use, reserves `dest` via an
    // allocation record so a crash mid-materialize is recoverable, and
    // either claims a recycled slot (renaming it to `dest`) or decides
    // we'll fresh-clone. The lock is dropped when this block returns —
    // before any slow git work runs.
    // ----------------------------------------------------------------
    debug!(target: "clone_pool::allocate", "allocate: acquiring pool lock");
    let claim_result: Result<AllocationClaim, CloneError> = (|| {
        let _lock = PoolLock::acquire(repo_dir)?;
        debug!(
            target: "clone_pool::allocate",
            "allocate: pool lock held; entering claim phase"
        );
        if read_pool_anchor(repo_dir)?.is_none() {
            // Local-only: the mirror's own HEAD, read under the pool lock,
            // which must never wait on origin.
            let head = canonicalize_commit(&template, "HEAD")?;
            write_pool_anchor(repo_dir, &head)?;
        }
        // Reserve the destination first so a crash during materialization
        // leaves a record that `reclaim_orphans_in` can resolve. The record's
        // dest_path is canonicalized at this point, but `dest` does not yet
        // exist, so `slot_id_for` falls back to the raw path — that's fine
        // as long as we use the same raw path on every subsequent lookup,
        // which we do (callers pass `dest` to `release`, and the record is
        // identified by hash of canonicalize(dest) || dest, deterministic
        // for the same input path).
        write_allocation_record(repo_dir, dest, base_commit)?;

        let cd = clones_dir(repo_dir);
        match take_free_slot(&cd, base_commit)? {
            Some(slot_path) => {
                // Atomic claim: after rename, the slot is no longer
                // visible to a concurrent `take_free_slot` scan. We can
                // safely drop the lock and finish prepping `dest`
                // out-of-band.
                debug!(
                    target: "clone_pool::allocate",
                    slot_path = %slot_path.display(),
                    recycled = true,
                    "allocate: claim resolved (recycled slot)"
                );
                std::fs::rename(&slot_path, dest)?;
                Ok(AllocationClaim::RecycledSlot)
            }
            None => {
                debug!(
                    target: "clone_pool::allocate",
                    recycled = false,
                    "allocate: claim resolved (fresh clone)"
                );
                Ok(AllocationClaim::FreshClone)
            }
        }
    })();
    let claim = match claim_result {
        Ok(c) => c,
        Err(e) => {
            // Failure during the claim phase (anchor / record /
            // rename). The record may or may not have been written;
            // drop it best-effort, and remove `dest` in case a partial
            // rename somehow left a directory (which shouldn't happen
            // but the call is cheap).
            warn!(
                target: "clone_pool::allocate",
                error = ?e,
                "allocate: failed in claim phase"
            );
            let _ = std::fs::remove_dir_all(dest);
            remove_allocation_record(repo_dir, dest);
            return Err(e);
        }
    };

    // ----------------------------------------------------------------
    // Phase 2: lock-free finishing.
    //
    // Slow git work (fetch / clone / reset / clean) on a path the
    // claim phase has already isolated from concurrent allocators.
    // Concurrent allocators with overlapping lifetimes can run their
    // own Phase 2 work in parallel with ours.
    // ----------------------------------------------------------------
    debug!(
        target: "clone_pool::allocate",
        "allocate: entering lock-free finishing phase"
    );
    let materialize_result = materialize_allocation(&template, repo_dir, dest, base_commit, &claim);
    if let Err(e) = materialize_result {
        warn!(
            target: "clone_pool::allocate",
            error = ?e,
            "allocate: failed in materialization phase"
        );
        let _ = std::fs::remove_dir_all(dest);
        remove_allocation_record(repo_dir, dest);
        return Err(e);
    }
    info!(
        target: "clone_pool::allocate",
        "allocate: materialization complete"
    );
    Ok(())
}

/// Ensure a detached, read-only worktree of the pool source repo checked
/// out at `branch`'s current tip exists at `<repo_dir>/tip-<branch>/`,
/// and return its path.
///
/// Resolves `branch`'s tip against origin (the canonical bare the pool
/// was seeded from), so the worktree reflects the real upstream tip. The
/// first call adds the worktree with `git worktree add --detach`, sharing
/// the mirror's object store. A later call hard-resets the existing
/// worktree to the current tip, fast-forwarding it to the latest
/// checked-out state. The worktree is a view only: it is never registered
/// as an allocation, retained, or returned as a writable clone.
///
/// Resolves the branch tip against origin before taking the pool lock,
/// since that resolution is origin network I/O. Only the local worktree
/// checkout holds the pool lock: it registers a linked worktree in the
/// mirror's git metadata and creates a directory under `repo_dir`, so that
/// step is serialized against itself and against the other structural
/// pool mutators.
fn tip_worktree(repo_dir: &Path, branch: &str) -> Result<PathBuf, CloneError> {
    let template = source_repo(repo_dir);
    let worktree = tip_worktree_path(repo_dir, branch);
    info!(
        target: "clone_pool::tip_worktree",
        repo_dir = %repo_dir.display(),
        branch = %branch,
        worktree = %worktree.display(),
        "tip_worktree: entry"
    );

    // Resolve the branch tip against origin, so the worktree reflects the
    // real upstream tip rather than the template's branch label (which the
    // pool keeps present-but-not-current — it lands objects but never
    // advances `refs/heads/*`). `resolve_input_to_sha` ls-remotes origin
    // for the authoritative sha, then a sha-direct fetch lands the objects
    // without touching `refs/heads/*` or `FETCH_HEAD`, preserving the
    // resolver's lock-free, race-safe property. This runs before the pool
    // lock is taken: it is origin network I/O, and the pool lock otherwise
    // serializes every allocation in the pool, so holding it across a
    // network round-trip would stall all of them on this one resolution.
    let tip = resolve_input_to_sha(&template, branch)?;

    let _lock = PoolLock::acquire(repo_dir)?;

    if worktree.exists() {
        // Refresh the existing worktree to the current tip. A hard reset
        // is fine for a read-only view: there is nothing in it to
        // preserve.
        debug!(
            target: "clone_pool::tip_worktree",
            worktree = %worktree.display(),
            tip = %tip,
            "tip_worktree: refreshing existing worktree to tip"
        );
        reset_to(&worktree, &tip)?;
    } else {
        debug!(
            target: "clone_pool::tip_worktree",
            worktree = %worktree.display(),
            tip = %tip,
            "tip_worktree: adding worktree at tip"
        );
        let worktree_str = worktree.to_string_lossy();
        run_git(
            &template,
            &["worktree", "add", "--detach", &worktree_str, &tip],
        )?;
    }

    info!(
        target: "clone_pool::tip_worktree",
        worktree = %worktree.display(),
        tip = %tip,
        "tip_worktree: ready"
    );
    Ok(worktree)
}

/// Build the manager **read view**: a native detached worktree off the
/// pool **source repo** (the non-shallow mirror), returning its path.
/// Because the mirror is non-shallow and holds the origin tips, the
/// `refs/retained/wip/**` archive, and the `refs/retained/merged/**`
/// ledger in one object store, this single worktree can `git show`/`diff`
/// the branch tip **and** any retained or merged sha — with no advance
/// knowledge of which sha and no shallow-graft synthesis.
///
/// `owner_key` scopes the worktree per reader (G9): two managers from
/// different projects get distinct worktrees and never race a hard-reset
/// on a shared one. See [`read_worktree_path`].
///
/// **G7 — tip-resolve is non-fatal.** The worktree is materialized
/// *unconditionally*. If `branch`'s tip can't be resolved against origin
/// (e.g. a topic branch merged + deleted upstream), we open at a
/// fallback (the mirror's local label for `branch`, else `HEAD`) and emit
/// a loud stale-tip warning rather than failing — the durably-held shas
/// the manager came to read remain readable by sha regardless of whether
/// the branch still exists. Only a mirror with *no* resolvable ref at all
/// is a hard error.
///
/// Resolves the branch tip against origin *before* taking the pool lock:
/// that resolution does origin network I/O (an `ls-remote`, and on a miss
/// a sha-direct fetch), and the pool lock otherwise serializes every
/// allocation in the pool — holding it across a network round-trip would
/// stall all of them on this one read view. Only the local worktree
/// checkout (registering a linked worktree and creating a directory under
/// `repo_dir`) holds the pool lock. The lease write that follows (see
/// below) takes the separate retain lock only after the pool lock is
/// released.
///
/// Anchors the checked-out commit with its own retaining ref before
/// returning: opening a read view is itself the commit's lease, so
/// nothing else has to keep that fact in sync with the checkout (see
/// [`set_read_view_lease`]). The write happens *after* the checkout, not
/// before: leasing first, then taking the pool lock to check out, would
/// open a window where a concurrent caller could remove the
/// not-yet-checked-out worktree out from under this call. A live view's
/// lease is never swept in between: [`RepoPool::prune_read_views`] treats a
/// lease as stale only when no live checkout stands behind it.
fn read_worktree(repo_dir: &Path, branch: &str, owner_key: &str) -> Result<PathBuf, CloneError> {
    let source = source_repo(repo_dir);
    let worktree = read_worktree_path(repo_dir, owner_key, branch);
    info!(
        target: "clone_pool::read_worktree",
        repo_dir = %repo_dir.display(),
        branch = %branch,
        worktree = %worktree.display(),
        "read_worktree: entry"
    );

    // Resolve the branch tip against origin so the view opens at the real
    // upstream tip — but never let an unresolvable tip deny the manager its
    // by-sha ledger reads (G7). This does origin network I/O
    // (`resolve_input_to_sha` ls-remotes and, on a miss, fetches), so it
    // runs before the pool lock is taken: the lock serializes local
    // claim/structural work across the whole pool, and holding it across a
    // network round-trip to origin would stall every allocation in the pool
    // on this one resolution.
    let checkout = match resolve_input_to_sha(&source, branch) {
        Ok(tip) => tip,
        Err(e) => {
            // Fall back to a stored last-known tip: the mirror's local
            // label for `branch` (kept present-but-not-current), else
            // the mirror's HEAD. Either is a valid GC-rooted checkout
            // point; the manager's actual targets are read by sha from
            // the full ODB regardless of which commit is checked out.
            // Both candidates are local-only lookups, so this fallback
            // needs no lock either.
            let fallback = canonicalize_commit(&source, branch)
                .or_else(|_| canonicalize_commit(&source, "HEAD"));
            match fallback {
                Ok(sha) => {
                    warn!(
                        target: "clone_pool::read_worktree",
                        branch = %branch,
                        fallback = %sha,
                        error = %e,
                        "read_worktree: branch tip unresolvable upstream \
                         (merged+deleted?); opening read view at fallback. \
                         By-sha ledger/retained reads are unaffected."
                    );
                    sha
                }
                Err(fe) => {
                    return Err(CloneError::from(io::Error::other(format!(
                        "read_worktree: cannot resolve {branch} tip \
                         ({e}) and no fallback ref in pool source: {fe}"
                    ))));
                }
            }
        }
    };

    {
        let _lock = PoolLock::acquire(repo_dir)?;

        let worktree_str = worktree.to_string_lossy();
        if worktree.exists() {
            // Refresh this owner's existing read view to the current tip. A
            // hard reset is safe — a read view holds nothing to preserve.
            reset_to(&worktree, &checkout)?;
        } else {
            run_git(
                &source,
                &["worktree", "add", "--detach", &worktree_str, &checkout],
            )?;
        }
    }

    // A read view is a reader's claim on the commit it checked out, so it
    // takes the same kind of retaining ref any other owner takes. Holding
    // the view and keeping its objects are then one fact rather than two
    // that can drift apart. A refresh (the worktree already existed above)
    // replaces this view's previous lease rather than adding to it.
    set_read_view_lease(
        repo_dir,
        &read_view_lease_namespace(owner_key, branch),
        &checkout,
    )?;

    info!(
        target: "clone_pool::read_worktree",
        worktree = %worktree.display(),
        checkout = %checkout,
        "read_worktree: ready"
    );
    Ok(worktree)
}

/// Resolve `input` (refname or sha) to a definite sha against `origin`,
/// guaranteeing the resolved sha's objects are reachable in `template`'s
/// object database.
///
/// # Race-free without locking
///
/// Every step is either a pure read ([`ls_remote_lookup`], [`has_commit`])
/// or writes only to git's per-object atomic object database
/// (`git fetch --no-write-fetch-head origin <sha>`). The resolver
/// **never reads or writes `FETCH_HEAD`** and **never touches
/// `refs/heads/*`** in any way that could race a concurrent allocator's
/// own Phase 2 fetch. This is the load-bearing property that
/// distinguishes this design (Shape A) from FETCH_HEAD-based shapes
/// rejected for clone-pool's lock-free Phase 2.
///
/// # Decision tree
///
/// 1. Ask origin whether `input` is an advertised refname
///    ([`ls_remote_lookup`], which writes nothing locally). If it is,
///    origin reports the authoritative sha for that name. Then ensure
///    the template has that sha — if not, sha-direct fetch from origin
///    lands it. Returns the resolved sha.
/// 2. Otherwise treat `input` as a commit-ish and canonicalize it
///    against the template's own object store
///    (`rev-parse --verify <input>^{commit}`). This is what resolves a
///    full or abbreviated sha whose objects the template already holds.
/// 3. Still unresolved: the template's object store is missing the
///    commit, so deepen it from origin and retry step 2.
///    - **Full object id** → sha-direct fetch of exactly that id. The
///      wire protocol names one complete object id per `want` line, so
///      this is the only input shape a sha-direct fetch can carry, and
///      it works only where the server opts in
///      (`uploadpack.allowAnySHA1InWant` / `allowReachableSHA1InWant`,
///      neither of them a git default) or over the always-permissive
///      local transport.
///    - **Any other input, including an abbreviated sha** →
///      [`deepen_template_from_origin_refs`], which lands the objects
///      behind every branch and tag origin advertises. An abbreviation
///      is a prefix, matched by git against a local object store; it can
///      never be sent over the wire, so the only way to resolve one is
///      to have the objects locally first. A full id that the server
///      refuses to serve directly also lands here, since a commit
///      reachable from a ref arrives with that ref's history.
///
/// Anything that survives all three steps resolves nowhere, and is
/// reported as a terminal [`CloneError::UnresolvableRef`] naming the
/// input, listing what was tried, and saying what to supply instead.
///
/// # Refname vs sha precedence
///
/// `git ls-remote <url> <pattern>` matches against advertised refs.
/// 40-hex shas are *not* advertised, so a sha input falls through to
/// step 2 cleanly. If a caller passes an ambiguous string that happens
/// to match a refname *and* is structurally a sha, the refname wins
/// (step 1 returns first) — this is the expected behavior for
/// commit-addressed APIs that occasionally see branch names.
fn resolve_input_to_sha(template: &Path, input: &str) -> Result<String, CloneError> {
    info!(target: "clone_pool::resolve", input = %input, "resolve_input_to_sha entry");
    let start = std::time::Instant::now();

    // Step 1: ls-remote against origin. Read-only; writes nothing
    // locally. `Ok(None)` means "no advertised ref matched"; we fall
    // through and treat `input` as a sha. `Err` propagates so genuine
    // ls-remote failures (network down, transport error) aren't
    // silently swallowed.
    if let Some(sha) = ls_remote_lookup(template, input)? {
        debug!(
            target: "clone_pool::resolve",
            input = %input,
            sha = %sha,
            "ls-remote hit; input is an advertised refname"
        );
        // Refname resolved at origin. Ensure objects are present in
        // template ODB. A sha-direct fetch is the only way to land
        // objects without touching refs/heads/* (which would race a
        // concurrent allocator running on a different branch) or
        // writing FETCH_HEAD (which would race a concurrent allocator
        // resolving a different input at the same time).
        if !has_commit(template, &sha)? {
            debug!(
                target: "clone_pool::resolve",
                input = %input,
                sha = %sha,
                "template ODB lacks sha; fetching by sha (--no-write-fetch-head)"
            );
            if let Err(e) = fetch_sha_into(template, "origin", &sha) {
                warn!(
                    target: "clone_pool::resolve",
                    input = %input,
                    sha = %sha,
                    error = %e,
                    elapsed_ms = start.elapsed().as_millis() as u64,
                    "sha-direct fetch for ls-remote-resolved refname failed"
                );
                return Err(e.into());
            }
        } else {
            debug!(
                target: "clone_pool::resolve",
                input = %input,
                sha = %sha,
                "template ODB already has sha; no fetch needed"
            );
        }
        info!(
            target: "clone_pool::resolve",
            input = %input,
            sha = %sha,
            resolution_path = "ls_remote_hit",
            elapsed_ms = start.elapsed().as_millis() as u64,
            "resolve_input_to_sha: resolved"
        );
        return Ok(sha);
    }

    // Step 2: not advertised by origin. Canonicalize `input` against
    // the template's own ODB. `rev-parse --verify <input>^{commit}`
    // accepts shas (full or abbreviated), local refnames cached in the
    // template (e.g. `refs/heads/feat/x` left behind by an older
    // bootstrap), `HEAD~N`, and so on — and crucially returns the
    // resolved *commit sha*, never the input string. Returning the
    // input string would break `reset_to(dest, refname)` because the
    // dest clone (cloned from the local template) does not carry
    // `refs/heads/*` from the source.
    if let Ok(sha) = canonicalize_commit(template, input) {
        debug!(
            target: "clone_pool::resolve",
            input = %input,
            sha = %sha,
            "resolve_input_to_sha: canonicalized locally without fetch"
        );
        info!(
            target: "clone_pool::resolve",
            input = %input,
            sha = %sha,
            resolution_path = "local",
            elapsed_ms = start.elapsed().as_millis() as u64,
            "resolve_input_to_sha: resolved"
        );
        return Ok(sha);
    }

    // Step 3: the commit is not in the template's object store, so
    // deepen the store from origin and retry step 2. `tried` accumulates
    // one human-readable clause per attempt; if every attempt misses it
    // becomes the body of the terminal error, so a manager reading the
    // failure knows what was already ruled out.
    let mut tried = vec![
        "asked origin for an advertised ref of that name (no match)".to_string(),
        "canonicalized against the template's object store (commit absent)".to_string(),
    ];

    // A sha-direct fetch names one COMPLETE object id per `want` line, so
    // it is attempted only for a full object id. Sending an abbreviation
    // is not a slower way to get the same answer, it is a guaranteed
    // `fatal: couldn't find remote ref <abbrev>` — a message that reads
    // like a missing commit whether or not the commit exists, which is
    // exactly how a live commit copied out of a document in short form
    // gets reported as unresolvable.
    if is_full_object_id(input) {
        debug!(
            target: "clone_pool::resolve",
            input = %input,
            "input is a full object id; fetching it directly (--no-write-fetch-head)"
        );
        match fetch_sha_into(template, "origin", input) {
            Ok(()) => {
                if let Some(sha) =
                    probe_commit(template, input).map_err(|e| could_not_confirm(input, e))?
                {
                    info!(
                        target: "clone_pool::resolve",
                        input = %input,
                        sha = %sha,
                        resolution_path = "sha_direct_fetch",
                        elapsed_ms = start.elapsed().as_millis() as u64,
                        "resolve_input_to_sha: resolved"
                    );
                    return Ok(sha);
                }
                tried.push(
                    "fetched that object id directly from origin (fetch reported \
                     success but the commit is still absent)"
                        .to_string(),
                );
            }
            Err(e) => {
                // Not fatal on its own: a server that has not opted into
                // serving arbitrary object ids refuses every such request,
                // including for commits it happily serves via a ref. The
                // ref sweep below is the answer for those.
                debug!(
                    target: "clone_pool::resolve",
                    input = %input,
                    error = %e,
                    "sha-direct fetch refused; falling through to the ref sweep"
                );
                tried.push(format!(
                    "fetched that object id directly from origin (refused: {})",
                    stderr_summary(&e.to_string())
                ));
            }
        }
    }

    // Land every object behind every branch and tag origin advertises,
    // then retry the canonicalization. This is what resolves an
    // abbreviated sha: an abbreviation is a prefix matched against a
    // local object store, so the objects have to be here first.
    let swept = match deepen_template_from_origin_refs(template) {
        Ok(0) => {
            tried.push(
                "swept origin's branches and tags (origin advertises none, or the \
                 template has no origin remote)"
                    .to_string(),
            );
            0
        }
        Ok(n) => {
            if let Some(sha) =
                probe_commit(template, input).map_err(|e| could_not_confirm(input, e))?
            {
                info!(
                    target: "clone_pool::resolve",
                    input = %input,
                    sha = %sha,
                    refs_swept = n,
                    resolution_path = "origin_ref_sweep",
                    elapsed_ms = start.elapsed().as_millis() as u64,
                    "resolve_input_to_sha: resolved"
                );
                return Ok(sha);
            }
            tried.push(format!(
                "fetched the history behind all {n} branches and tags origin \
                 advertises, then re-canonicalized (still no match)"
            ));
            n
        }
        Err(e) => {
            warn!(
                target: "clone_pool::resolve",
                input = %input,
                error = %e,
                "origin ref sweep failed"
            );
            // A sweep that failed established nothing about whether the
            // commit exists, so this is retryable, not `UnresolvableRef`.
            return Err(CloneError::Other(io::Error::new(
                e.kind(),
                format!(
                    "cannot resolve {input:?}: sweeping origin's branches and tags failed, \
                     so its absence is not established (retryable): {e}"
                ),
            )));
        }
    };

    warn!(
        target: "clone_pool::resolve",
        input = %input,
        refs_swept = swept,
        elapsed_ms = start.elapsed().as_millis() as u64,
        "resolve_input_to_sha: input resolves nowhere"
    );
    Err(unresolvable(template, input, &tried))
}

/// The retryable error for a probe that failed after origin's objects
/// landed: nothing established that `input` is absent.
fn could_not_confirm(input: &str, e: io::Error) -> CloneError {
    CloneError::Other(io::Error::new(
        e.kind(),
        format!(
            "cannot resolve {input:?}: probing for it after landing origin's objects \
             failed, so its absence is not established (retryable): {e}"
        ),
    ))
}

/// Build the terminal [`CloneError::UnresolvableRef`] for an input that
/// resolved nowhere.
///
/// The message is written for whoever has to act on it — typically an
/// orchestrator's manager agent reading a job's failure reason with no
/// human in the loop. It therefore names the offending input, lists what
/// was already tried so a retry of the same thing is visibly pointless,
/// and ends with the concrete correction: supply a branch, a tag, or a
/// complete object id. Abbreviations get one extra sentence, because
/// theirs is the one case where the input can be *almost* right — a
/// prefix that is too short to be unique, or one of a commit that is on
/// no branch or tag at origin (unpushed, or only ever in a local clone).
fn unresolvable(template: &Path, input: &str, tried: &[String]) -> CloneError {
    let mut details = format!(
        "cannot resolve {input:?} in {}: {}.",
        template.display(),
        tried.join("; "),
    );
    if is_abbreviated_object_id(input) {
        details.push_str(
            " An abbreviated commit id resolves only against commits origin \
             actually publishes: check that it is long enough to be unique and \
             that the commit has been pushed to a branch or tag.",
        );
    }
    details.push_str(" Supply a branch name, a tag, or a full commit SHA that exists on origin.");
    CloneError::UnresolvableRef {
        refspec: input.to_string(),
        details,
    }
}

/// `git rev-parse --verify <input>^{commit}` in `dir` — resolve any
/// commit-ish git can match against `dir`'s object store (a full or
/// abbreviated sha, a local refname, `HEAD~2`, …) to the full sha of the
/// **commit** it names, dereferencing annotated tags on the way.
///
/// Always returns the resolved sha, never the input string: a caller that
/// echoed the input back would hand a refname to `reset_to` in a clone
/// that does not carry the template's `refs/heads/*`.
fn canonicalize_commit(dir: &Path, input: &str) -> io::Result<String> {
    git_output(
        dir,
        &["rev-parse", "--verify", &format!("{input}^{{commit}}")],
    )
}

/// Resolve `input` to a commit in `dir`, telling a miss from a failed read:
/// `Ok(Some(sha))` found, `Ok(None)` no single commit matches (git exits 1
/// and, under `--quiet`, says nothing — true of an unknown name and of an
/// ambiguous abbreviation alike), and `Err` for anything else, since a probe
/// that could not run establishes nothing about whether the commit exists.
fn probe_commit(dir: &Path, input: &str) -> io::Result<Option<String>> {
    let out = git_untraced()
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{input}^{{commit}}"),
        ])
        .current_dir(dir)
        .output()?;
    if out.status.success() {
        return Ok(Some(
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
        ));
    }
    if out.status.code() == Some(1) && out.stderr.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    Err(io::Error::other(format!(
        "git rev-parse --verify {input} in {dir:?} failed: status={:?} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    )))
}

/// Whether `input` is a complete git object id: 40 hex characters under
/// SHA-1, 64 under SHA-256. Only this shape can ride a `want` line to a
/// server, so only this shape is worth a sha-direct fetch.
fn is_full_object_id(input: &str) -> bool {
    matches!(input.len(), 40 | 64) && input.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `input` looks like an *abbreviation* of an object id: hex, and
/// long enough for git to accept as a prefix (4 characters), but shorter
/// than a complete id. A hex string this short can equally be a legal
/// branch name (`cafe`, `dead`, `1234abc`) — nothing rejects one — so this
/// is a shape heuristic only, never sufficient on its own to conclude
/// `input` is a sha. [`resolves_as_ref`] answers the question this can't:
/// whether `input` actually *is* a ref in a given repo, as opposed to
/// merely being shaped like a sha abbreviation.
fn is_abbreviated_object_id(input: &str) -> bool {
    (4..40).contains(&input.len()) && input.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `input` resolves to an actual ref (branch, tag, or other named
/// ref) in `dir`, as opposed to resolving only as a raw object id (full or
/// abbreviated sha) or not resolving at all.
///
/// Distinguishes a hex-shaped branch name (e.g. `cafe` — a legal git
/// branch name that also happens to be valid hex) from a genuine sha
/// abbreviation. Git's own revision disambiguation always tries ref
/// interpretations before a sha-prefix interpretation and never warns
/// about the collision, so shape alone ([`is_abbreviated_object_id`])
/// cannot tell them apart; asking git directly can. `--symbolic-full-name`
/// prints the resolved ref's full name when `input` names one, and prints
/// nothing when `input` resolves only to a raw object (or not at all) —
/// the emptiness of that output, not the exit code (which is 0 for either
/// a ref or a bare object id), is what this function keys on.
fn resolves_as_ref(dir: &Path, input: &str) -> io::Result<bool> {
    let out = Command::new("git")
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            "--symbolic-full-name",
            input,
        ])
        .current_dir(dir)
        .output()?;
    Ok(out.status.success() && !out.stdout.is_empty())
}

/// Whether `input` addresses a commit by object id, so that allocation may
/// serve it straight from the pool's mirror without asking origin what it
/// names — the retain fast path.
///
/// Git resolves a ref before a sha prefix, so a sha-shaped input is only a
/// sha if no ref claims the name: not in the mirror ([`resolves_as_ref`]),
/// and — for an *abbreviated* id — not at origin either, because a branch
/// origin advertises is still that branch while the mirror has yet to hear
/// of it. A full object id skips the origin check: git itself takes a
/// complete id as an object name whatever refs exist, so that common case
/// costs no network round-trip.
///
/// An `Err` means the question could not be answered; callers skip the fast
/// path rather than guess, and ordinary resolution decides.
fn is_local_sha_input(repo_dir: &Path, input: &str) -> io::Result<bool> {
    let full = is_full_object_id(input);
    if !full && !is_abbreviated_object_id(input) {
        return Ok(false);
    }
    let mirror = source_repo(repo_dir);
    if resolves_as_ref(&mirror, input)? {
        return Ok(false);
    }
    if !full && ls_remote_lookup(&mirror, input)?.is_some() {
        return Ok(false);
    }
    Ok(true)
}

/// Collapse a multi-line git error into one line for embedding in a
/// message a manager reads.
fn stderr_summary(text: &str) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() > 200 {
        one_line.chars().take(200).collect::<String>() + "…"
    } else {
        one_line
    }
}

/// Land the objects behind every branch and tag `origin` advertises into
/// `template`'s object store, creating **no ref and no `FETCH_HEAD`**.
/// Returns how many refs were swept; `Ok(0)` means origin advertised
/// nothing (or the template has no origin), and no fetch ran.
///
/// # Why a sweep at all
///
/// An abbreviated commit id is a *prefix*, and git matches prefixes only
/// against a local object store — there is no wire request for "the
/// commit starting with these characters". The same is true of a full id
/// whose server has not opted into `uploadpack.allowAnySHA1InWant`. In
/// both cases the only way to resolve the input is to have the objects
/// locally, and the objects for anything origin publishes arrive with the
/// history of the refs that reach it.
///
/// # Why it is invisible to concurrent allocators
///
/// Each listed tip is fetched by its object id — `origin <oid>`, with no
/// destination ref — through [`quarantined_fetch`], so git updates no local
/// ref, `--no-write-fetch-head` suppresses the one file such a fetch would
/// otherwise write, and the history walked is exactly the history fetched. That keeps the two invariants clone-pool's lock-free
/// Phase 2 rests on: `refs/heads/*` is never moved (a concurrent
/// allocator resolving a different branch would race it) and `FETCH_HEAD`
/// is never written (a concurrent resolve of a different input would race
/// that). Objects land unreferenced, which is the shape the rest of the
/// pool already expects — see [`prepare_clone`], which sha-direct fetches
/// out of the template precisely because a resolved commit is routinely
/// in the template's object store and at none of its refs.
///
/// # Cost
///
/// This is the last resort in [`resolve_input_to_sha`], reached only
/// after a refname lookup and a local canonicalization have both missed.
/// It transfers whatever history of origin's branches and tags the
/// template lacks — bounded, but not small on a repository the template
/// was seeded shallowly from. `refs/heads/*` and `refs/tags/*` only:
/// hidden namespaces some hosts advertise (a forge's per-pull-request
/// refs, say) can outnumber the branches by orders of magnitude and hold
/// nothing a caller names.
fn deepen_template_from_origin_refs(template: &Path) -> io::Result<usize> {
    let refs = ls_remote_all_refs(template)?;
    if refs.is_empty() {
        return Ok(0);
    }
    debug!(
        target: "clone_pool::resolve",
        refs = refs.len(),
        "deepen_template_from_origin_refs: sweeping origin's branches and tags"
    );
    // Chunked so a repository with a very large ref count cannot overflow
    // the argument list. Ordinary repositories sweep in a single fetch.
    //
    // Each chunk fetches the listed *shas*, not the ref names, and walks
    // exactly those: what lands is what was walked, even if a ref moves
    // after the listing. (A server may refuse a sha that stopped being a tip
    // in between; that fails the sweep, retryably.) Fetching by id also
    // writes no ref, so concurrent sweeps have nothing to contend over.
    for chunk in refs.chunks(256) {
        let tips: Vec<&str> = chunk.iter().map(|(sha, _)| sha.as_str()).collect();
        let mut args: Vec<&str> = vec!["--no-tags", "--no-write-fetch-head", "origin"];
        args.extend_from_slice(&tips);
        quarantined_fetch(template, &args, &tips)?;
    }
    Ok(refs.len())
}

/// Every branch and tag `origin` advertises, as `(sha, refname)`, via
/// `git ls-remote --refs --heads --tags origin` (a pure read that writes
/// nothing locally). An unconfigured origin yields an empty list, matching
/// [`ls_remote_lookup`]'s no-origin handling: a template with no
/// upstream can still serve commits its own object store already holds.
/// An origin that is configured but cannot be asked is an error — an
/// empty list would read as "origin has nothing", which it has not said.
fn ls_remote_all_refs(template: &Path) -> io::Result<Vec<(String, String)>> {
    if !origin_configured(template)? {
        return Ok(Vec::new());
    }
    let stdout = git_output(
        template,
        &["ls-remote", "--refs", "--heads", "--tags", "origin"],
    )?;
    Ok(stdout.lines().filter_map(parse_ls_remote_line).collect())
}

/// `git ls-remote --exit-code origin <input>` — ask origin whether
/// `input` is an advertised refname, and if so return the sha origin
/// reports for it.
///
/// # Exit-code semantics
///
/// - 0 → at least one ref matched. Output is one or more
///   `<sha>\t<refname>\n` lines.
/// - 2 → no ref matched (when `--exit-code` is passed). We map this to
///   `Ok(None)` so callers can fall through to a sha-direct path.
/// - other non-zero → real error (transport, auth, malformed URL).
///   Surfaced as `Err`.
///
/// # No-origin handling
///
/// If the template has no `origin` remote configured (local-only test
/// fixtures, exotic setups), ls-remote fails with a recognizable error.
/// We treat that as "no advertised ref" (`Ok(None)`) so the resolver
/// can still serve commits that are already in the template ODB. A
/// refname input against a local-only template will fall through to
/// the sha-direct fetch in step 2 and fail with a clear error — which
/// is the right outcome (you can't resolve `master` against a repo
/// with no upstream to ask).
///
/// # Refname-vs-tag precedence
///
/// Only a ref named exactly by `input` counts: `refs/heads/<input>`, then
/// `refs/tags/<input>`, then `refs/<input>` (git's own rule, so a
/// forge-style `pull/1/head` names `refs/pull/1/head`), then `input` itself
/// when it is a fully-qualified refname or `HEAD`. A ref that merely ends in `input` — which
/// `ls-remote`'s tail matching also lists — is ignored, so `foo` never
/// resolves to `team/foo`. Branch before tag is the typical caller intent
/// for `target_branch`-style inputs: a branch named `v1.0` beats a tag
/// named `v1.0` when both exist.
///
/// # Annotated tag handling
///
/// `git ls-remote <url> <tag>` returns the *tag object* sha for
/// annotated tags. To land the commit the tag points at, we also
/// query `<input>^{}` which returns the dereferenced commit sha. When
/// both are reported, we prefer the dereferenced (`^{}`) sha because
/// that's the commit callers want to check out. Lightweight tags
/// report only the commit sha (no `^{}` entry), so the same logic
/// works uniformly.
fn ls_remote_lookup(template: &Path, input: &str) -> io::Result<Option<String>> {
    // `ls-remote`'s patterns match the *tail* of a refname, so `foo` also
    // lists `refs/heads/team/foo` and `refs/pull/1/foo`. Ask once for
    // `<input>` and `<input>^{}` (the peeled line of an annotated tag), then
    // keep only a line whose name is exactly one this input can name.
    let deref_pattern = format!("{input}^{{}}");
    let (status, stdout) = run_ls_remote(template, &[input, &deref_pattern])?;
    if !matches!(status, LsRemoteStatus::Match) {
        return Ok(None);
    }
    let advertised: Vec<(String, String)> =
        stdout.lines().filter_map(parse_ls_remote_line).collect();
    let mut candidates = vec![
        format!("refs/heads/{input}"),
        format!("refs/tags/{input}^{{}}"),
        format!("refs/tags/{input}"),
        // Git's own `refs/<name>` rule: `pull/1/head` is `refs/pull/1/head`.
        format!("refs/{input}^{{}}"),
        format!("refs/{input}"),
    ];
    if input.starts_with("refs/") || input == "HEAD" {
        candidates.push(deref_pattern.clone());
        candidates.push(input.to_string());
    }
    Ok(candidates.iter().find_map(|name| {
        advertised
            .iter()
            .find(|(_, refname)| refname == name)
            .map(|(sha, _)| sha.clone())
    }))
}

/// Whether `dir` has an `origin` remote, by `git config --get
/// remote.origin.url`'s exit code — git's stable API for the question:
/// 0 is set, 1 is unset. Any other outcome (a malformed config file, say)
/// is an error, never "unset": reading it as "no origin" would let a
/// resolver report a name as terminally unresolvable on the strength of a
/// repository it could not even read.
fn origin_configured(dir: &Path) -> io::Result<bool> {
    let out = Command::new("git")
        .args(["config", "--get", "remote.origin.url"])
        .current_dir(dir)
        .output()?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(io::Error::other(format!(
            "git config --get remote.origin.url in {dir:?} failed: status={:?} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))),
    }
}

/// Result of an `ls-remote --exit-code` invocation.
enum LsRemoteStatus {
    /// Exit 0: at least one ref matched.
    Match,
    /// Exit 2: no refs matched (with `--exit-code`).
    NoMatch,
    /// ls-remote failed with no-origin-configured (typical of
    /// local-only repos). Treated as `NoMatch` by callers.
    NoOrigin,
}

/// Invoke `git ls-remote --exit-code origin <patterns...>` against the
/// template. Returns the classified status plus stdout (only meaningful
/// for `Match`). Errors that aren't no-match / no-origin propagate as
/// `Err`.
///
/// # No-origin detection
///
/// Before invoking ls-remote we probe `git config --get
/// remote.origin.url` ([`origin_configured`]). Exit 0 = origin
/// configured, 1 = unset, anything else = an error (a malformed config,
/// say), never read as "unset".
/// `git config`'s exit code is git's stable API for this — locale-
/// independent and version-independent — so we never have to parse
/// ls-remote's stderr to classify the "no origin" case. The
/// post-ls-remote dispatch is then purely exit-code based:
/// 0 → `Match`, 2 → `NoMatch`, anything else → `Err`.
fn run_ls_remote(template: &Path, patterns: &[&str]) -> io::Result<(LsRemoteStatus, String)> {
    // Probe origin config first. Exit code is git's API for this query;
    // no stderr inspection. If origin is not configured (local-only
    // templates, exotic setups), short-circuit to `NoOrigin` so the
    // resolver can still serve commits already present in the template
    // ODB.
    if !origin_configured(template)? {
        return Ok((LsRemoteStatus::NoOrigin, String::new()));
    }

    let mut args: Vec<&str> = vec!["ls-remote", "--exit-code", "origin"];
    args.extend_from_slice(patterns);
    let start = std::time::Instant::now();
    let output = Command::new("git")
        .args(&args)
        .current_dir(template)
        .output()?;
    let elapsed_ms = start.elapsed().as_millis() as u64;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    match output.status.code() {
        // Exit 0 (match) and 2 (--exit-code: no match) are both expected
        // outcomes of the probe, not failures.
        Some(code @ (0 | 2)) => {
            debug!(
                target: "clone_pool::git",
                operation = "ls_remote",
                exit_code = code,
                elapsed_ms,
                dir = %template.display(),
                "git subprocess completed"
            );
            if code == 0 {
                Ok((LsRemoteStatus::Match, stdout))
            } else {
                Ok((LsRemoteStatus::NoMatch, stdout))
            }
        }
        Some(_) => {
            // Origin is configured (we probed above) but the command
            // failed for another reason — transport error, auth, bad
            // URL, etc. Surface as a real error; do not classify by
            // stderr substrings.
            let stderr = String::from_utf8_lossy(&output.stderr);
            warn!(
                target: "clone_pool::git",
                operation = "ls_remote",
                exit_code = output.status.code().unwrap_or(-1),
                elapsed_ms,
                dir = %template.display(),
                stderr = %stderr_excerpt(&output.stderr),
                "git subprocess exited non-zero"
            );
            Err(io::Error::other(format!(
                "git ls-remote --exit-code origin {patterns:?} in {} failed: {}",
                template.display(),
                stderr.trim()
            )))
        }
        None => Err(io::Error::other(format!(
            "git ls-remote --exit-code origin {patterns:?} in {} terminated by signal",
            template.display()
        ))),
    }
}

/// Parse one `<sha>\t<refname>` line. Returns `None` for blank /
/// malformed lines.
fn parse_ls_remote_line(line: &str) -> Option<(String, String)> {
    let mut parts = line.splitn(2, '\t');
    let sha = parts.next()?.trim();
    let refname = parts.next()?.trim();
    if sha.is_empty() || refname.is_empty() {
        return None;
    }
    Some((sha.to_string(), refname.to_string()))
}

/// Fetch `commit` from the retain repo directly into `dest` if the
/// retain repo holds it.
///
/// Used by the `RecycledSlot` finishing path so a retain-only commit
/// (one the bare upstream has not yet learned about, e.g. an
/// in-flight PR artifact imported via [`retain_commits`]) can be
/// checked out without first detouring through the template. The
/// fetch is SHA-direct so it lands the object under `FETCH_HEAD`
/// without creating any `refs/retained/**` ref in the clone —
/// [`reset_to`] later pins it as reachable from HEAD.
///
/// `Ok(true)` means we successfully fetched the commit;
/// `Ok(false)` means the retain repo does not have the commit (or
/// does not exist) and the caller should fall back to the
/// template-refresh path.
fn try_fetch_retain_only_commit_into(
    repo_dir: &Path,
    dest: &Path,
    commit: &str,
) -> io::Result<bool> {
    debug!(
        target: "clone_pool::retain_fetch",
        commit = %commit,
        "try_fetch_retain_only: entry"
    );
    let retain_repo = source_repo(repo_dir);
    if !retain_repo.exists() {
        debug!(
            target: "clone_pool::retain_fetch",
            retain_repo = %retain_repo.display(),
            "try_fetch_retain_only: retain repo absent; returning false"
        );
        debug!(
            target: "clone_pool::retain_fetch",
            success = false,
            "try_fetch_retain_only: completed"
        );
        return Ok(false);
    }
    debug!(
        target: "clone_pool::retain_fetch",
        "try_fetch_retain_only: retain repo exists; checking has_commit"
    );
    if !has_commit(&retain_repo, commit)? {
        debug!(
            target: "clone_pool::retain_fetch",
            commit = %commit,
            "try_fetch_retain_only: retain repo lacks commit; returning false"
        );
        debug!(
            target: "clone_pool::retain_fetch",
            success = false,
            "try_fetch_retain_only: completed"
        );
        return Ok(false);
    }
    // `commit` may be an abbreviation — `has_commit`'s `cat-file -e` resolves
    // those against the whole object database, but `git fetch`'s "want" line
    // requires a *complete* object id (a fetch by abbreviation fails outright
    // with "couldn't find remote ref"). Resolve to the full sha the retain
    // repo already has before fetching; the caller then resets `dest` to the
    // original (possibly abbreviated) `commit`, which resolves fine locally
    // once the object has landed.
    let full_sha = canonicalize_commit(&retain_repo, commit)?;
    let retain_repo_str = retain_repo
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 retain-repo path"))?;
    debug!(
        target: "clone_pool::retain_fetch",
        commit = %commit,
        full_sha = %full_sha,
        retain_repo = %retain_repo.display(),
        "try_fetch_retain_only: fetching commit from retain into dest"
    );
    if let Err(e) = run_git(dest, &["fetch", "--no-tags", retain_repo_str, &full_sha]) {
        warn!(
            target: "clone_pool::retain_fetch",
            commit = %commit,
            error = %e,
            "try_fetch_retain_only: git fetch failed"
        );
        return Err(e);
    }
    debug!(
        target: "clone_pool::retain_fetch",
        success = true,
        "try_fetch_retain_only: completed"
    );
    Ok(true)
}

/// Lock-free finishing pass for [`allocate`]. Performs whichever git
/// work the claim phase ([`AllocationClaim`]) deferred:
///
/// - [`AllocationClaim::RecycledSlot`]: `dest` already holds a renamed
///   slot. If the retain repo serves the commit (retain-only WIP),
///   fetch it directly from retain into `dest` and reset. Otherwise
///   resolve `base_commit` against origin via [`resolve_input_to_sha`]
///   (which lands objects in the template ODB as needed), then
///   [`prepare_clone`] fetches from `template`, resets, and cleans.
/// - [`AllocationClaim::FreshClone`]: `dest` is empty; clone fresh
///   from `template` (or, if the retain repo has the commit, clone
///   from template and fetch retained refs), then reset to the
///   resolved sha.
///
/// Retain-handling parity: both arms must consult the retain repo
/// *before* attempting an origin refresh. The retain repo is the
/// authoritative store for in-flight commits that the bare upstream
/// has not yet seen; a `git fetch origin <retain-only-sha>` (via
/// [`resolve_input_to_sha`]) would fail and the `unable to read tree`
/// checkout error would follow. The resolve helper therefore handles
/// only origin → template; the retain step is the caller's
/// responsibility.
///
/// `dest` is exclusively owned by this process for the duration of
/// this call (via the allocation record written by the claim phase),
/// so no further locking is needed for the success path. The template
/// and retain repo are read-only here; concurrent allocators reading
/// either are safe under git's own per-repo file locking. The resolve
/// helper is itself race-free without locking — see
/// [`resolve_input_to_sha`].
///
/// Slot-recovery contract: if the `RecycledSlot` finishing pass fails
/// — whether in the retain-fetch step, the resolve step
/// ([`resolve_input_to_sha`]), or [`prepare_clone`] itself —
/// the half-prepared `dest` is renamed back into `clones/` under a
/// briefly-reacquired pool lock before the error propagates. The
/// slot is a previously-valid recycled clone whose only fault was a
/// transient fetch failure, so wiping it would silently shrink the
/// pool by one slot on every transient hiccup. `FreshClone` failures,
/// by contrast, leave an unrecoverable partial directory and fall
/// through to the wrapper's `remove_dir_all`.
#[tracing::instrument(
    level = "info",
    name = "materialize_allocation",
    skip(template, repo_dir, dest, base_commit, claim),
    fields(dest = %dest.display())
)]
fn materialize_allocation(
    template: &Path,
    repo_dir: &Path,
    dest: &Path,
    base_commit: &str,
    claim: &AllocationClaim,
) -> Result<(), CloneError> {
    let claim_kind: &str = match claim {
        AllocationClaim::RecycledSlot => "RecycledSlot",
        AllocationClaim::FreshClone => "FreshClone",
    };
    info!(
        target: "clone_pool::materialize",
        claim = %claim_kind,
        base_commit = %base_commit,
        dest = %dest.display(),
        "materialize_allocation: entry"
    );
    match claim {
        AllocationClaim::RecycledSlot => {
            // Check the retain repo first, mirroring the FreshClone
            // arm: a retain-only commit (one the bare upstream has not
            // yet learned about, e.g. an in-flight PR artifact pushed
            // via `retain_commits`) must be pulled directly out of
            // retain into `dest`, because both `resolve_input_to_sha`
            // (which only consults origin) and `prepare_clone`
            // (which only fetches from the template) cannot reach
            // such a commit. If retain serves the commit, we skip the
            // template refresh entirely — there is no need to bloat
            // the template with retain-only commits, and the origin
            // would fail the fetch anyway.
            //
            // Whichever path lands the commit, the whole pass runs
            // *inside* the slot's failure-handling envelope so a fetch
            // error doesn't permanently shrink the pool: the
            // half-claimed slot is restored to `clones/` exactly the
            // same way `prepare_clone` failures are.
            // The closure is typed `Result<(), CloneError>`, not
            // `io::Result<()>`: `resolve_input_to_sha` classifies an
            // unresolvable commit-ish as the terminal
            // `CloneError::UnresolvableRef`, and an `io::Result`
            // boundary here would round-trip it through
            // `impl From<CloneError> for io::Error` and back, landing
            // it in `CloneError::Other`. The message would survive but
            // `is_retryable()` would flip to `true`, so a caller would
            // spend its whole retry budget on a ref that resolves
            // nowhere. Steps that genuinely produce `io::Error`
            // (`reset_to`, `prepare_clone`) widen into `CloneError`
            // instead, which loses nothing.
            let finish = (|| -> Result<(), CloneError> {
                debug!(
                    target: "clone_pool::materialize",
                    "materialize: RecycledSlot - probing retain"
                );
                // Speculative retain probe: if the retain repo serves
                // the commit, we use the retain fast-path. Any other
                // result — probe `Err` *or* `Ok(false)` — falls
                // through to the regular template path. The retain
                // probe is an optimization, never a precondition: a
                // probe failure (e.g. a non-existent object name)
                // must not abort the whole allocate.
                //
                // Only attempted for a full or abbreviated object id that is
                // NOT also a ref in the mirror. The retain repo is the
                // pool's mirror, so a refname — including a hex-shaped
                // branch name like `cafe`, which nothing rejects — always
                // resolves there too (to whatever local tip it last
                // landed). Taking the fast path on one would check out
                // that stale local tip instead of asking origin for the
                // branch's current one, silently reintroducing the
                // staleness `resolve_input_to_sha` exists to prevent, so
                // `is_local_sha_input` rules that out first — asking the
                // mirror, and for an abbreviation origin too, since a branch
                // origin advertises is that branch before the mirror has
                // heard of it.
                // Retain-only commits are themselves always addressed by
                // sha and never become refs, so this excludes no real
                // retain hit — including an abbreviated one, which
                // `try_fetch_retain_only_commit_into` resolves to a full sha
                // itself before fetching.
                let retain_probe = match is_local_sha_input(repo_dir, base_commit) {
                    Ok(true) => try_fetch_retain_only_commit_into(repo_dir, dest, base_commit),
                    Ok(false) => Ok(false),
                    Err(e) => Err(e),
                };
                match retain_probe {
                    Ok(true) => {
                        info!(
                            target: "clone_pool::materialize",
                            sha = %base_commit,
                            "materialize: retain-fast-path hit; staging from retain"
                        );
                        return reset_to(dest, base_commit).map_err(Into::into);
                    }
                    Ok(false) => {}
                    Err(e) => {
                        debug!(
                            target: "clone_pool::materialize",
                            input = %base_commit,
                            error = %e,
                            "materialize: RecycledSlot retain probe failed; \
                             falling through to template path (best-effort)"
                        );
                    }
                }
                // Resolve here, not at the top of materialize_allocation —
                // otherwise we'd try to resolve retain-only commits against
                // origin and fail (origin doesn't have them).
                debug!(
                    target: "clone_pool::materialize",
                    input = %base_commit,
                    "materialize: retain miss; calling resolve_input_to_sha"
                );
                let resolved = resolve_input_to_sha(template, base_commit)?;
                debug!(
                    target: "clone_pool::materialize",
                    resolved_sha = %resolved,
                    "materialize: prepare_clone"
                );
                prepare_clone(dest, template, &resolved).map_err(Into::into)
            })();
            if let Err(e) = finish {
                warn!(
                    target: "clone_pool::materialize",
                    error = ?e,
                    "materialize: RecycledSlot finishing failed; restoring slot"
                );
                // Restoration is four fallible steps, and every one of
                // them is a *second, independent* fault: it says
                // nothing about whether the ref that started this is
                // resolvable. So none of them may return in its own
                // right — a bare `?` here discards `e` entirely and
                // hands the caller a retryable `Other`, silently
                // downgrading a terminal `UnresolvableRef` and costing
                // it a full retry budget on a ref that resolves
                // nowhere. Each step instead yields an annotation
                // appended to `e`, which keeps its variant.
                //
                // The closure also scopes the pool lock: it is
                // re-acquired only for the restore, because the slot
                // index assignment must be race-free against
                // concurrent allocators' `take_free_slot` /
                // `next_slot_index`, and it is dropped as soon as the
                // rename lands.
                let restore = (|| -> Result<(), String> {
                    let _lock = PoolLock::acquire(repo_dir).map_err(|lock_err| {
                        format!("; additionally failed to re-acquire the pool lock: {lock_err}")
                    })?;
                    let cd = clones_dir(repo_dir);
                    std::fs::create_dir_all(&cd).map_err(|mkdir_err| {
                        format!(
                            "; additionally failed to create {}: {mkdir_err}",
                            cd.display()
                        )
                    })?;
                    let slot = next_slot_index(&cd).map_err(|slot_err| {
                        format!(
                            "; additionally failed to pick a free slot in {}: {slot_err}",
                            cd.display()
                        )
                    })?;
                    let restored = cd.join(slot.to_string());
                    std::fs::rename(dest, &restored).map_err(|rename_err| {
                        format!(
                            "; additionally failed to restore slot to {}: {rename_err}",
                            restored.display()
                        )
                    })
                })();
                if let Err(annotation) = restore {
                    // Restoration failed — fall through to the
                    // wrapper's `remove_dir_all` to avoid leaking a
                    // half-prepared dest. Annotate the original error
                    // so the operator sees both causes, *keeping its
                    // variant*.
                    warn!(
                        target: "clone_pool::materialize",
                        restore_error = %annotation,
                        "materialize: slot restoration also failed"
                    );
                    return Err(match e {
                        CloneError::UnresolvableRef { refspec, details } => {
                            CloneError::UnresolvableRef {
                                refspec,
                                details: format!("{details}{annotation}"),
                            }
                        }
                        other => {
                            CloneError::Other(io::Error::other(format!("{other}{annotation}")))
                        }
                    });
                }
                return Err(e);
            }
            Ok(())
        }
        AllocationClaim::FreshClone => {
            // Check the retain repo for the requested commit before
            // falling back to a fresh template clone. This handles the
            // AskManager yield path: after a yield, the WIP commit lives
            // only among the retained refs, not in any slot. Without
            // this check, allocate would fall through to `clone_local +
            // reset_to`, which fails with "fatal: reference is not a
            // tree" for a SHA the template's checked-out branches don't
            // reach.
            let retain_repo = source_repo(repo_dir);
            debug!(
                target: "clone_pool::materialize",
                "materialize: FreshClone - probing retain"
            );
            // Speculative retain probe: only take the retain fast-path
            // when `has_commit` definitively says yes. Any other
            // outcome — probe `Err` *or* `Ok(false)` — falls through
            // to the regular template clone. The retain probe is an
            // optimization, never a precondition: a probe error is
            // logged and treated as "fall through", not as a fatal env
            // error.
            //
            // Only attempted for a full or abbreviated object id that is
            // NOT also a ref in the mirror, for the same reason as the
            // RecycledSlot arm: the retain repo is the pool's mirror, so a
            // refname — including a hex-shaped branch name like `cafe`,
            // which nothing rejects — always resolves there too (to
            // whatever local tip it last landed), and taking the fast
            // path on it would check out that stale local tip instead of
            // asking origin for the branch's current one.
            // `is_local_sha_input` asks git — the mirror, and origin for an
            // abbreviation — rather than guessing from the input's shape.
            let local_sha = match is_local_sha_input(repo_dir, base_commit) {
                Ok(local) => local,
                Err(e) => {
                    debug!(
                        target: "clone_pool::materialize",
                        input = %base_commit,
                        error = %e,
                        "materialize: could not tell whether input is a sha; \
                         skipping the retain fast path"
                    );
                    false
                }
            };
            let retain_hit = local_sha
                && retain_repo.exists()
                && match has_commit(&retain_repo, base_commit) {
                    Ok(hit) => hit,
                    Err(e) => {
                        debug!(
                            target: "clone_pool::materialize",
                            input = %base_commit,
                            error = %e,
                            "materialize: FreshClone retain probe failed; \
                             falling through to template path (best-effort)"
                        );
                        false
                    }
                };
            if retain_hit {
                info!(
                    target: "clone_pool::materialize",
                    sha = %base_commit,
                    "materialize: retain-fast-path used (FreshClone)"
                );
                clone_local(template, dest)?;
                let retain_repo_str = retain_repo.to_str().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 retain-repo path")
                })?;
                // `base_commit` may be an abbreviation — `has_commit` above
                // resolves those against the whole object database, but
                // `git fetch`'s "want" line requires a *complete* object id
                // (a fetch by abbreviation fails outright with "couldn't
                // find remote ref"). Resolve to the full sha the retain
                // repo already has before fetching; `reset_to` below still
                // uses the original `base_commit`, which resolves fine
                // locally in `dest` once the object has landed.
                let full_sha = canonicalize_commit(&retain_repo, base_commit)?;
                // Fetch only the requested SHA's reachable objects from
                // the bare retain repo. A wildcard refspec like
                // `+refs/retained/*:refs/retained/*` would also pull
                // every other namespace's retained refs into the clone,
                // which then travel with the slot when it's recycled
                // and leak into unrelated allocations. Direct SHA fetch
                // lands the objects under FETCH_HEAD without creating
                // any `refs/retained/**` ref in the clone — `reset_to`
                // below pins them as reachable from HEAD. The retain
                // repo is a local bare git repo, so SHA-direct fetches
                // always work (no `uploadpack.allowAnySHA1InWant`
                // needed for local-path remotes).
                run_git(dest, &["fetch", "--no-tags", retain_repo_str, &full_sha])?;
                return reset_to(dest, base_commit).map_err(Into::into);
            }
            // No recycled clones and no retain repo hit — clone fresh
            // from template. Resolve the caller's input (refname or
            // sha) against origin first so the resolved sha's objects
            // are in the template's ODB before we clone-and-checkout.
            // Without this, `git checkout --detach <sha>` below would
            // fail with `fatal: unable to read tree` for any sha the
            // template never fetched.
            debug!(
                target: "clone_pool::materialize",
                input = %base_commit,
                "materialize: FreshClone - resolving and cloning from template"
            );
            let resolved = resolve_input_to_sha(template, base_commit)?;
            clone_local(template, dest)?;
            debug!(
                target: "clone_pool::materialize",
                resolved_sha = %resolved,
                "materialize: prepare_clone (FreshClone)"
            );
            // `prepare_clone`, not a bare `reset_to`: the resolved commit
            // is in the template's object store but routinely at none of
            // its refs, because resolution deliberately fetches objects
            // without moving `refs/heads/*`. `git clone` of the template
            // carries refs, and carries an object unreachable from any of
            // them only via the local hard-link optimization, which is
            // not guaranteed to run. Probing and sha-direct fetching from
            // the template covers both cases, and is what the
            // recycled-slot arm already does.
            let res = prepare_clone(dest, template, &resolved);
            if res.is_ok() {
                debug!(
                    target: "clone_pool::materialize",
                    resolved_sha = %resolved,
                    "materialize: prepare_clone completed"
                );
            }
            res.map_err(Into::into)
        }
    }
}

/// Fetch missing commit and reset. Used after moving a recycled clone to dest.
fn prepare_clone(dest: &Path, template: &Path, base_commit: &str) -> io::Result<()> {
    debug!(
        target: "clone_pool::prepare_clone",
        dest = %dest.display(),
        template = %template.display(),
        base_commit = %base_commit,
        "prepare_clone: entry"
    );
    let has = has_commit(dest, base_commit)?;
    debug!(
        target: "clone_pool::prepare_clone",
        has = has,
        "prepare_clone: probe complete"
    );
    if !has {
        let template_str = template
            .to_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 template path"))?;
        debug!(
            target: "clone_pool::prepare_clone",
            sha = %base_commit,
            "prepare_clone: sha-direct fetching from template"
        );
        // Sha-direct fetch: pull EXACTLY the requested commit, not
        // whatever template's HEAD/master happens to point at.
        // Template's local refs can lag origin — `resolve_input_to_sha`
        // deepens template's ODB via `--no-write-fetch-head` fetches
        // that deliberately do not update `refs/heads/*`, so the same
        // sha can be in template's ODB but not at any of template's
        // refs. A bare `git fetch <template>` would follow template's
        // HEAD-branch tip and miss the resolved sha entirely; the
        // subsequent `reset_to` would then fail with "fatal: reference
        // is not a tree". A sha-direct fetch works against local-path
        // sources without needing `uploadpack.allowAnySHA1InWant` and
        // sidesteps the stale-refs trap by naming the exact commit.
        if let Err(e) = run_git(
            dest,
            &[
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                template_str,
                base_commit,
            ],
        ) {
            warn!(
                target: "clone_pool::prepare_clone",
                error = %e,
                "prepare_clone: fetch from template failed"
            );
            return Err(e);
        }
    }
    debug!(
        target: "clone_pool::prepare_clone",
        "prepare_clone: reset_to"
    );
    reset_to(dest, base_commit)
}

/// Discard all uncommitted changes (tracked + untracked) in place.
/// The clone stays at its current HEAD; only the working-tree deltas are
/// dropped. Useful when abandoning an agent's in-progress work.
fn discard_changes(dir: &Path) -> io::Result<()> {
    run_git(dir, &["reset", "--hard", "HEAD"])?;
    run_git(dir, &["clean", "-fd"])?;
    Ok(())
}

/// Structured view of `git status --porcelain` for a working tree.
///
/// Returned by [`AllocatedClone::status`]. Each bucket holds paths
/// reported by porcelain in that category; a file can appear in more
/// than one bucket when both its index column (`X`) and worktree
/// column (`Y`) carry distinct status — e.g. `MM` (staged
/// modification with further unstaged edits) lands in both `staged`
/// and `modified`, and `AD` (added to index, then deleted in the
/// worktree) lands in both `staged` and `deleted`.
///
/// Bucket semantics:
///
/// - `modified` — worktree differs from the index (porcelain `Y == 'M'`).
/// - `untracked` — file is not in the index at all (`??`).
/// - `staged` — index differs from `HEAD` (`X` is one of `M A D R C`).
/// - `deleted` — file deleted in the index (`X == 'D'`) or in the
///   worktree (`Y == 'D'`).
///
/// Renames (`R  old -> new`) record the new path. Ignored entries
/// (`!!`) are not requested (the porcelain call doesn't pass
/// `--ignored`) and so never appear.
///
/// This type is intentionally not `Serialize` — callers needing a
/// stable wire format should map it themselves so changes to the
/// internal bucketing don't propagate as silent format breakage.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Status {
    /// Tracked files whose worktree contents differ from the index.
    pub modified: Vec<PathBuf>,
    /// Files present in the worktree but not in the index.
    pub untracked: Vec<PathBuf>,
    /// Files whose index entry differs from `HEAD` (staged adds,
    /// modifications, renames, or copies — and staged deletions,
    /// which also appear in `deleted`).
    pub staged: Vec<PathBuf>,
    /// Files deleted in the index or the worktree.
    pub deleted: Vec<PathBuf>,
}

/// Run `git status --porcelain` in `dir` and parse the output into a
/// [`Status`] snapshot. Used by [`AllocatedClone::status`]; pulled out
/// so the parser stays a pure function of the porcelain bytes (handy
/// for unit-testing with synthetic input).
fn status(dir: &Path) -> io::Result<Status> {
    let output = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(dir)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git status in {} failed: {}",
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(parse_status_porcelain(&String::from_utf8_lossy(
        &output.stdout,
    )))
}

/// Parse `git status --porcelain` (v1) stdout into a [`Status`].
///
/// Each non-empty line has the form `XY<space>path` where `X` is the
/// index status and `Y` is the worktree status. Untracked files are
/// `??`; renames are `R  old -> new` (we record the new path).
///
/// Bucketing follows the rules documented on [`Status`]: a file can
/// land in multiple buckets when both columns carry status.
fn parse_status_porcelain(stdout: &str) -> Status {
    let mut out = Status::default();
    for line in stdout.lines() {
        // Porcelain v1 line: two status chars, a space, then the path.
        // Anything shorter is malformed; skip defensively.
        if line.len() < 4 {
            continue;
        }
        let bytes = line.as_bytes();
        let x = bytes[0] as char;
        let y = bytes[1] as char;
        if bytes[2] != b' ' {
            continue;
        }
        let path_part = &line[3..];
        // Rename / copy: "<old> -> <new>". Record the destination.
        let path = match path_part.split_once(" -> ") {
            Some((_old, new)) => PathBuf::from(new),
            None => PathBuf::from(path_part),
        };
        // Untracked is exclusively `??` and never co-occurs with other
        // statuses — short-circuit so we don't double-bucket it as
        // staged-`?` or worktree-`?`.
        if x == '?' && y == '?' {
            out.untracked.push(path);
            continue;
        }
        // Index column: anything other than space (or `?`, handled
        // above) means the index differs from HEAD.
        if x != ' ' && x != '?' {
            out.staged.push(path.clone());
        }
        // Worktree column: 'M' is modification, 'D' is deletion. Other
        // worktree codes (e.g. 'U' unmerged) don't fit the documented
        // buckets and are left to a future expansion.
        if y == 'M' {
            out.modified.push(path.clone());
        }
        if y == 'D' || x == 'D' {
            out.deleted.push(path);
        }
    }
    out
}

/// Check if a git working tree has uncommitted changes to tracked files.
/// Unlike `is_clean`, this ignores untracked files.
fn has_uncommitted_changes(dir: &Path) -> io::Result<bool> {
    // -uno excludes untracked files from the output
    let output = Command::new("git")
        .args(["status", "--porcelain", "-uno"])
        .current_dir(dir)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!("git status failed: {}", stderr)));
    }
    Ok(!output.stdout.is_empty())
}

/// Delete every `refs/retained/**` ref from a clone's local refs.
///
/// Called from [`release`] before a clone is renamed into a recycled slot,
/// so retained refs from one job never leak into the next allocator that
/// claims the slot. The mirror is the authoritative store for retained
/// commits — clones should never carry `refs/retained/**` of their own
/// once they're back in the pool.
///
/// Listing uses `for-each-ref --format=%(refname) refs/retained` and each
/// match is deleted with `update-ref -d`. A clone with no such refs is a
/// no-op (the for-each-ref output is empty). Caller must hold the pool
/// lock; deletions are best-effort scoped to refs under `refs/retained/`,
/// nothing else is touched.
fn strip_retained_refs(clone_dir: &Path) -> io::Result<()> {
    for refname in list_refs(clone_dir, "%(refname)", "refs/retained")? {
        run_git(clone_dir, &["update-ref", "-d", &refname])?;
    }
    Ok(())
}

/// Release a repo clone back to the pool for reuse.
///
/// Fails if the clone has uncommitted changes to tracked files. Untracked
/// files are cleaned up automatically. On success, resets and moves to a
/// free slot inside `<repo_dir>/clones/`.
///
/// Ordering contract (all under one pool-lock acquisition):
/// 1. anchor check — reject misrouted clones before touching them
/// 2. dirty-tree check — reject if tracked-file changes exist
/// 3. sanitize — `git reset --hard HEAD` + `git clean -fd`
/// 4. rename into the next free slot
/// 5. drop the allocation record
///
/// The anchor check must be under the lock to close a TOCTOU against a
/// concurrent [`allocate`] that may be writing the anchor for a brand-new
/// pool. Lock-hold is bounded by the cost of `git clean -fd`, which
/// scales with the *untracked* footprint of the clone (build artifacts,
/// generated files) — not by tracked-file changes. For pools backed by
/// repos with large build trees this can be seconds, not milliseconds.
fn release(clone_dir: &Path, repo_dir: &Path) -> io::Result<()> {
    let _lock = PoolLock::acquire(repo_dir)?;
    if let Some(anchor) = read_pool_anchor(repo_dir)? {
        if !has_commit(clone_dir, &anchor)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "clone at {} does not contain pool anchor commit {} \
                     (likely released to the wrong pool — anchor commit \
                     absent from clone's object database)",
                    clone_dir.display(),
                    anchor
                ),
            ));
        }
    }
    if has_uncommitted_changes(clone_dir)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "clone at {} has uncommitted changes, cannot release",
                clone_dir.display()
            ),
        ));
    }
    run_git(clone_dir, &["reset", "--hard", "HEAD"])?;
    run_git(clone_dir, &["clean", "-fd"])?;
    // Strip any `refs/retained/**` refs the clone accumulated (e.g. via
    // the wildcard fetch path that predated C6, or any future code that
    // writes such refs into a clone). Without this, a recycled slot
    // would carry one job's retained refs into the next allocator that
    // picks it up. Done under the pool lock, after the dirty/anchor
    // checks pass and before the slot rename, so concurrent allocators
    // never observe a partially-stripped slot.
    strip_retained_refs(clone_dir)?;

    let cd = clones_dir(repo_dir);
    std::fs::create_dir_all(&cd)?;
    let slot = next_slot_index(&cd)?;
    let dest = cd.join(slot.to_string());
    std::fs::rename(clone_dir, &dest)?;
    // Best-effort: drop the allocation record now that the clone is
    // back in the recycled pool. We do this while still holding the
    // lock so `reclaim_orphans_in` never sees a phantom entry.
    remove_allocation_record(repo_dir, clone_dir);
    Ok(())
}

/// Re-base a live clone onto `new_commit` in place, without releasing
/// it back to the pool and re-allocating.
///
/// This is the fast path for the "release then immediately re-acquire
/// at a different commit" pattern (high-churn callers like build
/// sandboxes): it holds the pool lock once and never renames the
/// directory through a recycled slot, where release + allocate would
/// take the lock twice and round-trip the clone in and out of
/// `clones/`. The clone keeps its path and its allocation record stays
/// valid throughout — the caller's handle remains usable, now pointing
/// at `new_commit`.
///
/// **Destructive.** Like [`reset_to`], this discards all uncommitted
/// work and any commits not reachable from `new_commit`. Callers that
/// need to preserve WIP must [`retain_commits`] first (exactly as they
/// would before [`release`]).
///
/// Lock scoping mirrors [`allocate`]: the pool lock guards only the
/// brief check against shared pool state, and the slow git work runs
/// lock-free so concurrent pool operations are not stalled by a slow
/// upstream.
///
/// 1. Lock held — anchor check: reject a clone misrouted from another
///    pool. The anchor is shared pool state, so the read is serialized
///    against a concurrent [`allocate`] that may be writing it for a
///    brand-new pool.
/// 2. Lock-free — materialize at `new_commit`:
///    - fetch `new_commit` if absent: from the template, then the retain
///      repo (which may hold a WIP commit after a yield), mirroring
///      [`materialize_allocation`].
///    - `reset_to(new_commit)`: detach, hard reset, clean.
///    - strip `refs/retained/**` so the reused clone starts as clean a
///      slate as a fresh allocation.
///
/// Phase 2 touches only the live clone's own working tree and object
/// store; the template and retain repo are read as remotes (fetched
/// from, never written), exactly as [`allocate`]'s lock-free finishing
/// phase does. The clone already holds a live allocation record and is
/// never visible to a concurrent [`allocate`]'s slot scan, so no shared
/// pool state is read or written outside the lock.
fn reuse_at(clone_dir: &Path, repo_dir: &Path, new_commit: &str) -> io::Result<()> {
    // ----------------------------------------------------------------
    // Phase 1: lock-protected anchor check.
    //
    // The anchor is shared pool state. Reading it under the lock closes
    // a TOCTOU against a concurrent `allocate` writing the anchor for a
    // brand-new pool. The lock is dropped when this block returns —
    // before any slow git work runs.
    // ----------------------------------------------------------------
    {
        let _lock = PoolLock::acquire(repo_dir)?;
        if let Some(anchor) = read_pool_anchor(repo_dir)? {
            if !has_commit(clone_dir, &anchor)? {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "clone at {} does not contain pool anchor commit {} \
                         (likely a clone from the wrong pool — anchor commit \
                         absent from clone's object database)",
                        clone_dir.display(),
                        anchor
                    ),
                ));
            }
        }
    }

    // ----------------------------------------------------------------
    // Phase 2: lock-free materialization.
    //
    // Slow git work (fetch / reset / clean) on the live clone's own
    // working tree and object store. The template and retain repo are
    // read as remotes only. None of this touches shared pool state, so
    // a slow upstream here never stalls concurrent pool operations.
    // ----------------------------------------------------------------
    if !has_commit(clone_dir, new_commit)? {
        let template = source_repo(repo_dir);
        let template_str = template
            .to_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 template path"))?;
        run_git(clone_dir, &["fetch", template_str])?;
        // Still missing? The commit may be a retained WIP commit that
        // only lives in the bare retain repo — the same `pool.git`
        // mirror `template` already points at. Fetch it by SHA (lands
        // under FETCH_HEAD without creating any refs/retained ref in the
        // clone; reset_to pins it as reachable from HEAD). `git fetch`'s
        // want line requires a complete object id, so canonicalize a
        // possibly-abbreviated `new_commit` against the mirror first —
        // an abbreviation sent over the wire fails with "couldn't find
        // remote ref", matching the sibling fetch-by-sha sites.
        if !has_commit(clone_dir, new_commit)? && has_commit(&template, new_commit)? {
            let full_sha = canonicalize_commit(&template, new_commit)?;
            run_git(clone_dir, &["fetch", "--no-tags", template_str, &full_sha])?;
        }
    }
    reset_to(clone_dir, new_commit)?;
    strip_retained_refs(clone_dir)
}

/// Remove all recycled slots for a named repo in the pool.
///
/// Takes the pool lock for the repo, then removes the entire
/// `<repo_dir>/clones/` subdirectory. The repo's other state
/// (mirror, anchor, lock, allocated) is untouched — only the recycled
/// slots are wiped.
fn clean_clones(repo_dir: &Path) -> io::Result<()> {
    let cd = clones_dir(repo_dir);
    if !cd.exists() {
        return Ok(());
    }
    let _lock = PoolLock::acquire(repo_dir)?;
    match std::fs::remove_dir_all(&cd) {
        Ok(()) => Ok(()),
        // Idempotent under concurrency: the `exists` check above is a
        // TOCTOU against a racing `clean`/`clean_all` on the same repo —
        // both can observe the directory present, then serialize on the
        // lock, and the loser would otherwise fail on an already-removed
        // directory. A missing clones dir means the eviction is already
        // done, which is exactly what this call wanted.
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Retain a list of commit SHAs in the pool's mirror.
///
/// A sha not yet present in the mirror is fetched from `clone_dir` (see
/// [`import_sha`]), deepening `clone_dir` first if it is shallow (see
/// [`ensure_source_complete`]) — so the mirror's completeness never
/// depends on how `clone_dir` was obtained — and is then anchored under
/// the encoded `namespace`'s ref path (see [`refname::wip_ref`]) so the
/// objects survive the clone being released back to the pool. Future
/// iterations can recover these commits via [`allocate`], which checks
/// the retained refs before falling back to a template clone.
///
/// `namespace` scopes the retained refs, e.g. `"pr-3"`. This allows
/// [`drop_retained_refs`] to clean up all refs for a given job atomically.
///
/// SHAs that are already present in the retain repo are skipped
/// (idempotent) — including the deepen: a replay where every requested
/// sha is already retained never touches `clone_dir`'s network state, even
/// if `clone_dir` is shallow. If a SHA does not exist in `clone_dir`, it is
/// silently skipped rather than failing — this prevents a stale retain
/// list from breaking the release path.
///
/// Errors with [`io::ErrorKind::NotFound`] if the pool's mirror does not
/// exist yet — this never lazily builds one, since a mirror it fabricated
/// would lack the `origin` remote and `gc.auto=0` that [`RepoPool::init`]
/// sets up.
fn retain_commits(
    clone_dir: &Path,
    repo_dir: &Path,
    namespace: &str,
    retain_shas: &[Sha],
) -> io::Result<()> {
    if retain_shas.is_empty() {
        return Ok(());
    }

    // Validate the namespace once, up front — before any network I/O or
    // object import runs — and keep the encoded prefix so the per-item
    // ref paths below (`{wip_prefix}{sha}`) don't re-validate. Deferring
    // this to the per-item ref-path construction would let it run only
    // after `ensure_source_complete` may run a full deepen fetch and
    // after `import_sha` has already landed objects into the retain
    // repo, so an illegal namespace would fail after that work, leaving
    // unanchored objects behind and the call partially applied.
    let wip_prefix = refname::wip_prefix(namespace)?;

    // Retained WIP refs land in the pool's mirror, built by
    // `RepoPool::init`. The mirror carries the `origin` remote a later
    // `init` call's `ensure_branch` needs and the `gc.auto=0` that
    // protects retained objects from a repack; a lazily `git init
    // --bare`'d stand-in would have neither, and would then permanently
    // wedge the pool (a later `init` would see the mirror already
    // present and skip straight to `ensure_branch`, which fails forever
    // against a repo with no `origin`). So this fails loudly instead of
    // fabricating one.
    let retain_repo = source_repo(repo_dir);
    if !retain_repo.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "retain_commits: pool at {} is not initialized; call \
                 RepoPool::init first",
                repo_dir.display()
            ),
        ));
    }

    // Classify every requested sha *once*, before taking any lock or
    // touching the network, and drive both the deepen decision and the
    // import loop below from this single classification — probing twice
    // (once here, once in the loop) would risk the two disagreeing about
    // what needs importing.
    enum Retention<'a> {
        /// Already anchored by *some* namespace in the mirror. Still
        /// needs this call's own ref written (see the loop below); no
        /// object transfer needed.
        AlreadyPresent(&'a Sha),
        /// Present in `clone_dir` but not yet in the mirror: needs an
        /// object transfer, then a ref.
        NeedsImport(&'a Sha),
        /// Absent from `clone_dir` too — a stale retain list entry.
        /// Silently skipped (no ref, no import) so a stale list never
        /// fails the release path.
        SkipAbsent,
    }
    let mut plan = Vec::with_capacity(retain_shas.len());
    for sha in retain_shas {
        let sha_str = sha.as_str();
        if has_commit(&retain_repo, sha_str).unwrap_or(false) {
            plan.push(Retention::AlreadyPresent(sha));
            continue;
        }
        // We use `?` here (rather than `.unwrap_or(false)` as above)
        // because the retention contract requires that a transient probe
        // failure against `clone_dir` surfaces: collapsing a fork/exec
        // error or a "not a git repo" outcome into "absent" would
        // silently skip retaining a SHA that may then be GC'd before the
        // next call. Genuine absence (exit 1) still returns `Ok(false)`.
        if has_commit(clone_dir, sha_str)? {
            plan.push(Retention::NeedsImport(sha));
        } else {
            plan.push(Retention::SkipAbsent);
        }
    }

    // Resolve the network side before taking any lock, and only when an
    // import actually needs it: deepening a shallow `clone_dir` fetches
    // from its own `origin`, which may be a real remote, so a replay
    // where every requested sha is already retained — the common
    // idempotent case — stays a no-op instead of paying for (or failing
    // on) a deepen nothing needs.
    if plan.iter().any(|p| matches!(p, Retention::NeedsImport(_))) {
        ensure_source_complete(clone_dir)?;
    }

    // Land and verify every sha's history before anchoring any, with no
    // lock held: fetching objects and walking them write no ref, so they
    // need no ordering against other retain-namespace operations, and
    // holding the lock across them would stall every one of those (and a
    // `prune_read_views` waiting on it under the pool lock). Each fetch is
    // from the now-complete *local* `clone_dir` into the *local* mirror.
    //
    // An already-present sha needs no import: every object in the mirror
    // arrived with its whole history (see `import_sha`'s quarantine), so
    // presence means complete. A failure here (transport, disk, corruption, or an undeepenable
    // shallow source surfaced earlier by `ensure_source_complete`) surfaces
    // as `Err` rather than silently dropping a commit the caller asked to
    // retain — if `retain_commits` succeeds, the listed present commits are
    // archived.
    let mut anchor = Vec::with_capacity(plan.len());
    for item in &plan {
        match item {
            Retention::SkipAbsent => {}
            Retention::AlreadyPresent(sha) => anchor.push(*sha),
            Retention::NeedsImport(sha) => {
                import_sha(&retain_repo, clone_dir, sha.as_str())?;
                anchor.push(*sha);
            }
        }
    }

    // Anchor each sha under THIS namespace, even one some other namespace
    // already holds: that owner is free to drop its own, so without a ref of
    // its own the caller would believe it holds a commit another teardown
    // can reclaim. `update-ref` to the same value is a no-op, so this stays
    // idempotent. The retain lock orders these writes against a concurrent
    // drop of the namespace.
    let _lock = PoolLock::acquire_retain(repo_dir)?;
    for sha in anchor {
        let sha_str = sha.as_str();
        reftxn::set_ref(&retain_repo, &format!("{wip_prefix}{sha_str}"), sha_str)?;
    }

    Ok(())
}

/// Anchor a read view's checkout at `sha` under `namespace`
/// (`readview/<digest>`, see [`read_view_lease_namespace`]), replacing
/// any lease this same view currently holds for a different sha.
///
/// One retain-lock critical section: the new lease is written before any
/// stale one is removed, so the view's current checkout is never
/// momentarily unleased, and every ref left under `namespace` when this
/// returns names `sha` — a refresh to a new tip does not leave the old
/// tip's lease behind to accumulate across the view's lifetime.
fn set_read_view_lease(repo_dir: &Path, namespace: &str, sha: &str) -> Result<(), CloneError> {
    let target = source_repo(repo_dir);
    let keep = refname::wip_ref(namespace, sha)?;
    let prefix = refname::wip_prefix(namespace)?;

    let _lock = PoolLock::acquire_retain(repo_dir)?;
    reftxn::set_ref(&target, &keep, sha)?;

    let stale: Vec<String> = list_refs(&target, "%(refname)", &prefix)?
        .into_iter()
        .filter(|l| *l != keep)
        .collect();
    reftxn::delete_refs(&target, &stale).map_err(CloneError::from)
}

/// Whether `s` has the shape [`read_view_digest`] produces: 16 lowercase
/// hex digits.
fn is_read_view_digest(s: &str) -> bool {
    s.len() == 16
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Digests of every read view that is live under `source`: registered with
/// git as a worktree (`git worktree list --porcelain`), not marked
/// prunable, and with its checkout directory present. A view's digest is
/// recovered from its registered path, which [`read_worktree_path`] built
/// as `read-<digest>` — the same digest [`read_view_lease_namespace`] keys
/// its lease by — so no owner registry is needed to tell which leases are
/// still in use.
fn live_read_view_digests(source: &Path) -> io::Result<std::collections::HashSet<String>> {
    let out = Command::new("git")
        .args(["worktree", "list", "--porcelain"])
        .current_dir(source)
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "git worktree list --porcelain in {source:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut digests = std::collections::HashSet::new();
    for block in text.split("\n\n") {
        let mut path: Option<&str> = None;
        let mut prunable = false;
        for line in block.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                path = Some(p);
            } else if line == "prunable" || line.starts_with("prunable ") {
                prunable = true;
            }
        }
        let Some(path) = path.map(Path::new) else {
            continue;
        };
        if prunable || !path.is_dir() {
            continue;
        }
        if let Some(digest) = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.strip_prefix(READ_VIEW_DIR_PREFIX))
            .filter(|d| is_read_view_digest(d))
        {
            digests.insert(digest.to_string());
        }
    }
    Ok(digests)
}

/// Remove all retained refs under the encoded `namespace` from the pool's
/// mirror, in one atomic transaction: every ref goes, or none do.
///
/// This is called at PR-job teardown (Merged / Abandoned / NoChanges) to
/// reclaim objects stored during AskManager yield cycles and to prevent the
/// retain repo from accumulating stale entries across jobs.
///
/// The function is idempotent: if no refs exist for the given namespace (or
/// if the mirror doesn't exist at all), it returns `Ok(())` without error.
fn drop_retained_refs(repo_dir: &Path, namespace: &str) -> io::Result<()> {
    // A caller namespace encodes under `refs/retained/wip/`, so it can
    // never name a ledger entry and needs no reserved-word guard against
    // `refs/retained/merged/**`. The `readview` namespace read views
    // lease under is refused to callers at the public entry points
    // (`check_caller_namespace`); this function also serves the read-view
    // code itself, which drops leases there. An empty or malformed
    // namespace is refused by the encoder.
    let prefix = refname::wip_prefix(namespace)?;
    let retain_repo = source_repo(repo_dir);
    if !retain_repo.exists() {
        return Ok(());
    }

    // Serialize against concurrent retain_commits / drop_retained_refs so
    // the enumerate-then-delete pass can't race a concurrent ref add: the
    // delete transaction is atomic over the refs it's given, but it can't
    // know about a ref added to this namespace after for-each-ref already
    // ran, so without the lock that ref would survive the drop.
    let _lock = PoolLock::acquire_retain(repo_dir)?;

    let refs = list_refs(&retain_repo, "%(refname)", &prefix)?;
    reftxn::delete_refs(&retain_repo, &refs)
}

/// Record `sha` in the durable merged-sha ledger:
/// `refs/retained/merged/<sha>` in the mirror. The **write-through
/// record** of a merge result — written on every successful merge and
/// never auto-dropped, so a manager can read a merged sha long after the
/// job that produced it is gone. (Job WIP namespaces are still dropped at
/// teardown; only `merged/` persists.)
///
/// Idempotent: re-recording an already-ledgered sha is a no-op, so a
/// kedge crash/replay between merge and ledger-write is harmless (INV-4,
/// G3).
///
/// **Fetch-if-absent (G4).** A merge oid created by a backend the pool
/// never saw — GitHub's merge commit being the motivating case — is not
/// yet in the mirror. When `sha` is absent, this sha-direct fetches it
/// from origin before writing the ref. If it still can't be landed (not
/// reachable upstream, offline), the call fails **loudly** rather than
/// writing a dangling ledger ref the read view would later surface as
/// `bad object`.
fn record_merged(repo_dir: &Path, sha: &str) -> Result<(), CloneError> {
    let target = source_repo(repo_dir);

    // The mirror is `RepoPool::init`'s responsibility: it carries the
    // `origin` remote the fetch-if-absent step below needs and the
    // `gc.auto=0` that protects retained objects from a repack. A
    // lazily `git init --bare`'d stand-in would have neither, and would
    // then permanently wedge the pool — a later `init` would see the
    // mirror already present and skip straight to `ensure_branch`,
    // which fails forever against a repo with no `origin`. So this
    // fails loudly instead of fabricating one.
    if !target.exists() {
        return Err(CloneError::Other(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "record_merged: pool at {} is not initialized; call \
                 RepoPool::init first",
                repo_dir.display()
            ),
        )));
    }

    // G4 fetch-if-absent. Git's object DB tolerates a concurrent retain
    // writer, and the ancestry-free sha-direct fetch can't perturb another
    // caller's refs.
    // Probe with `unwrap_or(false)`: a probe error (e.g. `cat-file -e` on a
    // malformed object name) is treated as "not confirmed present", so we
    // fall through to the fetch attempt rather than propagating a retryable
    // `Other`. The object's real presence is re-confirmed after the fetch,
    // where only a definite absence is terminal.
    if !has_commit(&target, sha).unwrap_or(false) {
        let upstream = template_origin_url(repo_dir)?;
        // Two failure modes, classified differently so a transient blip
        // never permanently loses a ledger entry:
        //   * fetch *errors* (transport, auth, disk-full, offline). A
        //     just-merged sha was pushed to this same origin, so it is
        //     reachable there by construction — a fetch failure is thus
        //     almost always operational, not proof the sha is gone. Return
        //     a *retryable* `Other` so the write-through ledger entry can be
        //     retried/reconciled instead of being permanently dropped. (For
        //     a sha-direct fetch a genuinely-absent object also surfaces as
        //     a fetch error rather than a success-with-absence, so this arm
        //     deliberately errs toward retryable.)
        //   * fetch *succeeds* yet the sha is still absent (below): origin
        //     really does not have it — terminal (`UnresolvableRef`);
        //     retrying cannot conjure it.
        if let Err(e) = fetch_sha_into(&target, &upstream, sha) {
            return Err(CloneError::Other(io::Error::other(format!(
                "record_merged: sha-direct fetch of merged sha {sha} from \
                 origin failed (retryable): {e}"
            ))));
        }
        // After the fetch, only a definite "absent" is terminal: a probe
        // that fails establishes nothing, so it surfaces as retryable.
        let landed = has_commit(&target, sha).map_err(|e| {
            CloneError::Other(io::Error::new(
                e.kind(),
                format!(
                    "record_merged: could not confirm merged sha {sha} after fetching it \
                     from origin (retryable): {e}"
                ),
            ))
        })?;
        if !landed {
            return Err(CloneError::UnresolvableRef {
                refspec: sha.to_string(),
                details: format!(
                    "record_merged: merged sha {sha} not present after \
                     sha-direct fetch from origin (not reachable upstream)"
                ),
            });
        }
    }

    // Write the durable ledger ref. It is named by `sha` itself and only
    // ever set to `sha`, so a concurrent writer can only write the same
    // value, `update-ref` to that value is a no-op under replay, and no
    // namespace operation can reach it — it needs no lock.
    reftxn::set_ref(&target, &refname::merged_ref(sha), sha).map_err(CloneError::from)
}

/// Anchor an **already-present** `sha` under `namespace` by creating a ref
/// under the encoded `namespace` (see [`refname::wip_ref`]) in the retain
/// target — even when the object is already retained under a *different*
/// namespace.
///
/// This is the G5 primitive: a dependent/stacked job building on a base a
/// sibling produced must hold its **own** job-scoped retain ref on that
/// base, so the producer's teardown (`drop_retained` of the producer's
/// namespace) can't reclaim the borrowed base out from under it.
///
/// Distinct from [`retain_commits`], which imports each sha by fetching it
/// from a working clone (skipping only the transfer when the mirror already
/// holds the object, and anchoring the caller's namespace either way). This
/// needs no clone: it is a pure `update-ref` against the retain target for
/// a sha that must already be present:
/// - `Ok(true)` — the ref was created (object present).
/// - `Ok(false)` — the object isn't in the retain target; can't anchor a
///   phantom. The caller borrowed a base that was never retained — treat
///   as a precondition violation, not a transient error.
fn retain_borrowed(repo_dir: &Path, namespace: &str, sha: &str) -> Result<bool, CloneError> {
    let refname = refname::wip_ref(namespace, sha)?;
    let target = source_repo(repo_dir);
    if !target.exists() || !has_commit(&target, sha)? {
        return Ok(false);
    }
    // Present means complete: every object in the mirror arrived with its
    // whole history (see `import_sha`'s quarantine).
    let _lock = PoolLock::acquire_retain(repo_dir)?;
    reftxn::set_ref(&target, &refname, sha)?;
    Ok(true)
}

fn next_slot_index(clones_dir: &Path) -> io::Result<u32> {
    if !clones_dir.exists() {
        return Ok(0);
    }
    let mut max = 0u32;
    for entry in std::fs::read_dir(clones_dir)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str() {
            if let Ok(n) = name.parse::<u32>() {
                max = max.max(n + 1);
            }
        }
    }
    Ok(max)
}

/// Find a free slot that contains the target commit. Falls back to any
/// free slot if none have it.
fn take_free_slot(clones_dir: &Path, preferred_commit: &str) -> io::Result<Option<PathBuf>> {
    if !clones_dir.exists() {
        return Ok(None);
    }
    let mut fallback: Option<PathBuf> = None;
    for entry in std::fs::read_dir(clones_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        if has_commit(&path, preferred_commit).unwrap_or(false) {
            return Ok(Some(path));
        }
        if fallback.is_none() {
            fallback = Some(path);
        }
    }
    Ok(fallback)
}

// ---------------------------------------------------------------
// Allocation records
// ---------------------------------------------------------------

/// On-disk allocation record. One JSON file per live clone sits
/// under `<repo_dir>/allocated/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct AllocationRecord {
    pid: u32,
    dest_path: PathBuf,
    allocated_at: u64,
    base_commit: String,
}

/// Schema version embedded in every written record. Bumped if the
/// envelope structure changes; a mismatch on read yields an error.
const ALLOCATION_RECORD_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
struct AllocationEnvelope {
    schema_version: u32,
    #[serde(flatten)]
    record: AllocationRecord,
}

/// Derive the per-allocation slot id from the destination path. Hash
/// Hash the destination path as the record's slot id.
///
/// Input is lexically normalized first via [`normalize_path`] so
/// callers can pass relative (`./foo`), absolute (`/abs/foo`),
/// dot-prefixed (`foo/./bar`), or trailing-slash (`foo/`) variants
/// and have them all hash to the same id. Symlinks are not resolved
/// (no filesystem I/O), so distinct paths that point through symlinks
/// to the same directory still hash differently.
///
/// `canonicalize` is deliberately not used — it requires the path to
/// exist, but [`allocate`] writes the record *before* materializing
/// `dest`. Lexical normalization stays consistent across allocate /
/// release / adopt regardless of whether `dest` exists yet.
fn slot_id_for(dest: &Path) -> String {
    let mut hasher = DefaultHasher::new();
    normalize_path(dest).hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Lexically normalize `p`: make absolute (resolving relatives through
/// the current working directory), collapse `./`, resolve `..`, strip
/// trailing slashes. No filesystem I/O — symlinks are *not* resolved.
///
/// Used by [`slot_id_for`] so input variations map to a single slot
/// id. Relative-path normalization depends on the calling process's
/// cwd; callers that may operate from a different cwd between
/// allocate and release should pass absolute paths.
fn normalize_path(p: &Path) -> PathBuf {
    let mut out = if p.is_absolute() {
        PathBuf::new()
    } else {
        std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"))
    };
    for comp in p.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                out.push(comp.as_os_str());
            }
            std::path::Component::Normal(name) => {
                out.push(name);
            }
        }
    }
    out
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Atomically write an allocation record for `dest`. Creates the
/// allocated dir on first use. Tempfile + rename keeps the file
/// torn-free for any concurrent reader.
fn write_allocation_record(repo_dir: &Path, dest: &Path, base_commit: &str) -> io::Result<()> {
    let alloc_dir = allocated_dir(repo_dir);
    std::fs::create_dir_all(&alloc_dir)?;
    let slot = slot_id_for(dest);
    let target = alloc_dir.join(format!("{}.json", slot));

    let envelope = AllocationEnvelope {
        schema_version: ALLOCATION_RECORD_SCHEMA_VERSION,
        record: AllocationRecord {
            pid: std::process::id(),
            dest_path: dest.to_path_buf(),
            allocated_at: now_unix_secs(),
            base_commit: base_commit.to_string(),
        },
    };
    let bytes = serde_json::to_vec_pretty(&envelope)
        .map_err(|e| io::Error::other(format!("serializing allocation record: {e}")))?;

    let tmp = alloc_dir.join(format!(".{}.json.tmp-{}", slot, std::process::id()));
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, &target)?;
    Ok(())
}

/// Remove the record for a clone at `dest`. Best-effort; missing
/// records (eg. from a pool that predates this version) are ignored.
fn remove_allocation_record(repo_dir: &Path, dest: &Path) {
    let alloc_dir = allocated_dir(repo_dir);
    let slot = slot_id_for(dest);
    let _ = std::fs::remove_file(alloc_dir.join(format!("{}.json", slot)));
}

/// Check whether `pid` is a live process on the current host.
///
/// Uses `kill(pid, 0)` — the portable POSIX existence probe (sends no
/// signal). Returns `true` on success (process exists, we can signal
/// it) or `EPERM` (process exists, signalling denied — still alive
/// from clone-pool's standpoint). Returns `false` only on `ESRCH`
/// (no such process). Unknown errnos are conservatively treated as
/// "alive" so a false positive (not reclaiming a live clone) is
/// preferred to a false negative (reclaiming a clone whose owner is
/// still running).
fn is_process_alive(pid: u32) -> bool {
    // The `u32 -> pid_t` (i32) cast wraps for pids >= 2^31, but every
    // OS we target caps pid_max well below i32::MAX, and the pid always
    // comes from a record we wrote for a real process — so the cast is
    // lossless in practice.
    //
    // SAFETY: `kill(pid, 0)` performs no signal delivery; it's a
    // dedicated existence probe defined by POSIX. No invariants in our
    // address space are touched.
    let ret = unsafe { libc::kill(pid as libc::pid_t, 0) };
    let alive = if ret == 0 {
        true
    } else {
        match io::Error::last_os_error().raw_os_error() {
            Some(libc::ESRCH) => false,
            Some(libc::EPERM) => true,
            _ => true,
        }
    };
    debug!(
        target: "clone_pool::is_process_alive",
        pid = pid,
        alive = alive,
        "is_process_alive: liveness probe"
    );
    alive
}

/// Read a single allocation record. Returns an error for malformed or
/// schema-mismatched files so the caller can decide whether to skip
/// or surface the failure.
fn read_allocation_record(path: &Path) -> io::Result<AllocationRecord> {
    let bytes = std::fs::read(path)?;
    let env: AllocationEnvelope = serde_json::from_slice(&bytes).map_err(|e| {
        io::Error::other(format!("parsing allocation record {}: {e}", path.display()))
    })?;
    if env.schema_version != ALLOCATION_RECORD_SCHEMA_VERSION {
        return Err(io::Error::other(format!(
            "allocation record {} has schema_version {} (expected {})",
            path.display(),
            env.schema_version,
            ALLOCATION_RECORD_SCHEMA_VERSION,
        )));
    }
    Ok(env.record)
}

/// Walk allocation records whose `dest_path` lies within `scope` and
/// process those whose owning PID is no longer alive. For each matching
/// dead-PID record:
///
/// - If `dest_path` is a valid clone, it is force-cleaned
///   (`git reset --hard HEAD` + `git clean -fd`) and renamed into a
///   fresh recycled slot under `<repo_dir>/clones/`.
/// - If `dest_path` is half-materialized (crash mid-clone), it is
///   force-removed.
/// - If `dest_path` is gone (record outlived its clone), nothing on
///   disk changes.
///
/// In every case the allocation record itself is removed. Live
/// allocations, and records whose `dest_path` is outside `scope`, are
/// left untouched.
///
/// `scope` is matched lexically: both it and each record's `dest_path`
/// are run through [`normalize_path`] (no filesystem I/O, no symlink
/// resolution), then `dest_path.starts_with(scope)`. Pass an absolute
/// `scope`; a relative one is resolved against the current directory.
///
/// Returns the number of in-scope dead-PID records *processed*,
/// regardless of whether they corresponded to a reclaimable slot, a
/// half-formed directory, or a phantom. Errors are propagated — a
/// partial pass is possible (earlier records processed before a later
/// failure).
///
/// Safe to call multiple times; holds the same exclusive `flock` as
/// [`allocate`] and [`release`] so it never races them.
///
/// Returns `CloneError`, not `io::Error`, because it propagates
/// [`reclaim_one`]'s errors verbatim. An `io::Result` here would
/// funnel those through `impl From<CloneError> for io::Error`, which
/// flattens every non-`Other` variant to its message text — silently
/// converting a terminal classification into a retryable one for the
/// public wrapper that re-wraps the result.
#[tracing::instrument(
    level = "info",
    name = "reclaim_orphans",
    skip(repo_dir, scope),
    fields(repo_dir = %repo_dir.display(), scope = %scope.display())
)]
fn reclaim_orphans_in(repo_dir: &Path, scope: &Path) -> Result<usize, CloneError> {
    let scope = normalize_path(scope);
    info!(
        target: "clone_pool::reclaim_orphans",
        scope = %scope.display(),
        "reclaim_orphans_in: entry"
    );
    // Serialize with concurrent allocate/release on the same pool.
    // Acquire BEFORE checking alloc_dir existence — otherwise a racing
    // allocator can create the directory + drop a record between our
    // check and our scan, and we'd return 0 while a real record exists.
    let _lock = PoolLock::acquire(repo_dir)?;
    let alloc_dir = allocated_dir(repo_dir);
    if !alloc_dir.exists() {
        return Ok(0);
    }

    let mut processed = 0usize;
    let mut scanned = 0usize;
    for entry in std::fs::read_dir(&alloc_dir)? {
        let entry = entry?;
        let path = entry.path();
        // Skip the tempfiles write_allocation_record leaves on partial writes.
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.ends_with(".json") || name.starts_with('.') {
            continue;
        }
        let record = match read_allocation_record(&path) {
            Ok(r) => r,
            Err(e) => {
                // Corrupt or schema-mismatched records are left in
                // place for manual inspection rather than silently
                // dropped. Surface them so operators see them.
                warn!(
                    target: "clone_pool::reclaim_orphans",
                    path = %path.display(),
                    error = %e,
                    "reclaim_orphans_in: corrupt allocation record"
                );
                return Err(e.into());
            }
        };
        scanned += 1;
        // Only touch records whose destination is under `scope`. This
        // keeps a reclaim sweep from clobbering clones owned by an
        // unrelated subtree whose logical workflow may outlive the OS
        // process that allocated it.
        if !normalize_path(&record.dest_path).starts_with(&scope) {
            debug!(
                target: "clone_pool::reclaim_orphans",
                pid = record.pid,
                decision = "skip",
                reason = "out_of_scope",
                "reclaim_orphans_in: record skipped (dest_path outside scope)"
            );
            continue;
        }
        let alive = is_process_alive(record.pid);
        if alive {
            debug!(
                target: "clone_pool::reclaim_orphans",
                pid = record.pid,
                alive = alive,
                decision = "skip",
                reason = "alive_pid",
                "reclaim_orphans_in: record skipped (owning process alive)"
            );
            continue;
        }
        debug!(
            target: "clone_pool::reclaim_orphans",
            pid = record.pid,
            alive = alive,
            decision = "reclaim",
            "reclaim_orphans_in: reclaiming orphaned record (owning process dead)"
        );
        reclaim_one(repo_dir, &record)?;
        let _ = std::fs::remove_file(&path);
        processed += 1;
    }
    info!(
        target: "clone_pool::reclaim_orphans",
        scanned = scanned,
        reclaimed = processed,
        "reclaim_orphans_in: summary"
    );
    Ok(processed)
}

// ---------------------------------------------------------------
// Public opaque API
// ---------------------------------------------------------------

/// Error returned by fallible clone-pool operations.
///
/// The distinction callers act on is whether a failure is *terminal* —
/// guaranteed not to succeed if retried with the same inputs. The only
/// condition clone-pool states with certainty is
/// [`CloneError::UnresolvableRef`]: a commit-ish that does not resolve
/// will never resolve until the refspec itself is corrected. Every
/// other failure is reported as [`CloneError::Other`], for which a
/// retry *may* help (a transient fetch failure) or may not (a missing
/// template) — clone-pool does not claim to tell those apart. Use
/// [`CloneError::is_retryable`] to branch on this.
///
/// Marked `#[non_exhaustive]`: future versions may distinguish more
/// terminal conditions, so `match` arms must include a wildcard.
#[derive(Debug)]
#[non_exhaustive]
pub enum CloneError {
    /// A commit-ish (branch, tag, `HEAD`, full or abbreviated SHA) could
    /// not be resolved to a commit, either locally or via a fetch from
    /// origin. Terminal: retrying with the same refspec cannot succeed.
    UnresolvableRef {
        /// The refspec that failed to resolve.
        refspec: String,
        /// Human-readable detail naming the repo and which resolution
        /// steps were attempted.
        details: String,
    },
    /// Any other failure (filesystem, git transport, lock, parse, ...),
    /// wrapping the underlying error. Not known to be terminal; see
    /// [`CloneError::is_retryable`].
    Other(io::Error),
}

impl CloneError {
    /// Whether retrying the operation is *not ruled out*.
    ///
    /// Returns `false` only for definitively terminal failures
    /// (currently just [`CloneError::UnresolvableRef`]). A `true` result
    /// means the failure is not one clone-pool can prove is permanent —
    /// it does **not** guarantee a retry will succeed (the underlying
    /// cause may still be permanent, e.g. a missing template).
    ///
    /// Known follow-up: a `fatal: unable to read tree` or
    /// `reference is not a tree` failure currently routes through
    /// [`CloneError::Other`] and reports as retryable. After the
    /// `acquire`-time origin refresh in [`allocate`], that error
    /// indicates a real inconsistency (corrupted bare, partial fetch)
    /// rather than the stale-template race it used to mask — a future
    /// classification pass should escalate it (probably via a new
    /// non-retryable variant) so callers don't spend their full retry
    /// budget on it. Leaving as-is for now keeps the public API
    /// stable for v0.2 consumers; the upstream refresh already makes
    /// the bad case exceedingly rare in practice.
    pub fn is_retryable(&self) -> bool {
        !matches!(self, CloneError::UnresolvableRef { .. })
    }
}

impl std::fmt::Display for CloneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CloneError::UnresolvableRef { details, .. } => f.write_str(details),
            CloneError::Other(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for CloneError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CloneError::Other(e) => Some(e),
            CloneError::UnresolvableRef { .. } => None,
        }
    }
}

impl From<io::Error> for CloneError {
    fn from(e: io::Error) -> Self {
        CloneError::Other(e)
    }
}

impl From<CloneError> for io::Error {
    fn from(e: CloneError) -> Self {
        match e {
            CloneError::Other(io) => io,
            other => io::Error::other(other.to_string()),
        }
    }
}

/// A git commit SHA — typically the full 40-char hex output of
/// `git rev-parse <ref>^{commit}`.
///
/// Newtype over `String` with `#[serde(transparent)]`, so journaled
/// records see the bare SHA string. Distinct from branch / tag /
/// refspec strings: positions that accept any commitish (e.g.
/// [`AllocatedClone::reset_to`], [`AllocatedClone::has_commit`])
/// keep `&str` parameters. `Sha` only appears where the value is
/// genuinely a SHA — returns of resolve/head, retained-commit
/// identity, push CAS arguments, [`PushOutcome`] /
/// [`PreflightResult`] fields.
///
/// `Sha: AsRef<str>` so it round-trips into the commitish positions
/// without an explicit `.as_str()` call.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Sha(String);

impl Sha {
    /// Construct from any string-like value. No validation performed —
    /// the caller is responsible for ensuring the string is a real SHA
    /// (clone-pool methods that return `Sha` always do).
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    /// Borrow the inner string slice.
    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Consume the `Sha` and return the inner `String`.
    pub fn into_string(self) -> String {
        self.0
    }
}

impl AsRef<str> for Sha {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for Sha {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl From<String> for Sha {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<&str> for Sha {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

/// A clone pool — a collection of per-repo clone pools rooted at a directory.
///
/// `Pool` is a cheap handle (just a path); construction does no I/O and
/// does not create on-disk state. Per-repo state is created lazily by
/// [`RepoPool::init`] or [`RepoPool::allocate`].
///
/// Serializes transparently as its root path string (via `serde`), so
/// callers can persist a `Pool` field in their config without writing
/// custom (de)serialization.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Pool {
    root: PathBuf,
}

impl Pool {
    /// Construct a handle for the pool rooted at `path`. No I/O performed.
    pub fn open(path: impl AsRef<Path>) -> Self {
        Self {
            root: path.as_ref().to_path_buf(),
        }
    }

    /// Root directory of the pool. Useful for display in CLI/diagnostics.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Handle for the named repo within this pool. Idempotent — no I/O.
    pub fn repo(&self, name: &str) -> RepoPool {
        RepoPool {
            root: self.root.join(name),
        }
    }

    /// Enumerate the initialized repos in this pool. A directory is
    /// considered a repo iff it has a pool source repo (`pool.git/`).
    /// Returns repos sorted by name.
    pub fn repos(&self) -> Result<Vec<RepoPool>, CloneError> {
        if !self.root.exists() {
            return Ok(Vec::new());
        }
        let mut entries: Vec<_> = std::fs::read_dir(&self.root)?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .filter(|e| source_repo(&e.path()).exists())
            .collect();
        entries.sort_by_key(|e| e.file_name());
        Ok(entries
            .into_iter()
            .map(|e| RepoPool { root: e.path() })
            .collect())
    }

    /// Remove recycled slots in every initialized repo in the pool. Other
    /// per-repo state (template, anchor, retain repo, allocation records)
    /// is preserved.
    pub fn clean_all(&self) -> Result<(), CloneError> {
        for repo in self.repos()? {
            repo.clean()?;
        }
        Ok(())
    }
}

/// A single repo's pool — owns one template, recycled slots, retain
/// repo, anchor, and allocation records. All clones produced by this
/// pool share a single anchor commit (the template's HEAD at first
/// allocation), enforced by [`AllocatedClone::release`].
///
/// Serializes transparently as its umbrella directory path string (via
/// `serde`), so callers can persist a `RepoPool` field in their config
/// without writing custom (de)serialization.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RepoPool {
    root: PathBuf,
}

/// Result of [`RepoPool::reachable`] — whether a sha is durably readable
/// from the pool's read view (G10). Typed so callers branch on a real
/// distinction rather than parsing `git`'s `bad object` stderr; mirrors
/// the spirit of curia's `dispatch_invariant::assert_shas_reachable`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reachable {
    /// A ref in the pool points directly at the object — a
    /// `refs/retained/merged/<sha>` ledger entry or a live retained WIP
    /// anchor — so it is durably held: `git show <sha>` in a read worktree
    /// succeeds and a GC preserves it.
    Held,
    /// No ref in the pool points at the object: it is absent, only an
    /// ancestor of a retained ref rather than a retained sha itself, or a
    /// dangling object a GC could prune (e.g. its only retained namespace
    /// was dropped). A read view naming it is not guaranteed to resolve
    /// it — treat it as permanently unavailable, not a retryable transport
    /// error.
    NotHeld,
}

/// Advisory result of [`RepoPool::preflight_push_retained`]. Models a
/// GitHub-style pre-merge check: snapshot the upstream's current state
/// at this instant and report whether a fast-forward would land.
///
/// **Treat as advisory.** Between preflight and
/// [`RepoPool::push_retained_to_upstream`], upstream may move. The push
/// uses a `--force-with-lease` compare-and-swap based on the SHA you
/// pass it (typically `target_at` from this result) so concurrent merges
/// are rejected rather than silently overwritten.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreflightResult {
    /// Upstream's current SHA for `target_branch`. `None` if the branch
    /// does not exist upstream.
    pub target_at: Option<Sha>,
    /// `Some(true)` if the proposed SHA is a fast-forward over
    /// `target_at` (i.e. `target_at` is an ancestor of the proposed SHA).
    /// `Some(false)` if not (would require a rebase or non-FF push).
    /// `None` when the target branch is missing.
    pub fast_forward_ok: Option<bool>,
    /// True if the proposed SHA equals `target_at` — pushing would be a
    /// no-op. Distinct from `fast_forward_ok` because callers may want
    /// to surface "already merged" differently from "would be a merge".
    pub already_at_tip: bool,
}

/// Outcome of [`RepoPool::push_retained_to_upstream`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PushOutcome {
    /// Push succeeded. Upstream's `target_branch` advanced from
    /// `previous_tip` to `merged_sha` (the SHA the caller pushed).
    /// `previous_tip` is the same value the caller passed as
    /// `expected_target_at` — its correctness is established by
    /// `--force-with-lease`'s atomic server-side check (which succeeded,
    /// otherwise we would not be in this variant).
    Pushed { merged_sha: Sha, previous_tip: Sha },
    /// The proposed SHA already was the target tip — no push attempted.
    AlreadyAtTip { tip: Sha },
    /// `--force-with-lease` rejected: upstream's `target_branch` is no
    /// longer at `expected_target_at`. `current_tip` is where it is now.
    /// Caller should re-preflight and retry with the new `target_at`.
    LeaseStale { current_tip: Sha, expected: Sha },
    /// The push was rejected as not a fast-forward — `sha` is not a
    /// descendant of `current_tip`. Caller must rebase or pick a
    /// different push strategy; retrying as-is won't help.
    NotFastForward { current_tip: Sha },
    /// `target_branch` does not exist upstream. Caller should create it
    /// out-of-band before attempting the push.
    TargetBranchMissing,
    /// Some other git failure (network, auth, transport, ...). The
    /// `reason` is the captured stderr, suitable for surfacing in logs.
    OtherGitError { reason: String },
}

/// Outcome of [`RepoPool::push_retained_branch_to_remote`].
///
/// Distinct from [`PushOutcome`] because the semantics differ. The
/// remote-branch primitive is for *creating* a per-PR-head ref on a
/// remote (e.g. a fork's GitHub repo) — there is no compare-and-swap
/// lease, no "fast-forward over an existing branch" workflow, and no
/// "branch missing" precondition. The interesting distinctions for
/// callers are "we created it", "it already pointed at our SHA"
/// (idempotent retry of a prior success), and "it already exists at a
/// *different* SHA" (a concurrent caller got there first).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemotePushOutcome {
    /// The push succeeded — the remote ref now points at `sha`. This
    /// covers both "ref was newly created" (the expected PR-head-branch
    /// case) and "ref existed at an ancestor and was fast-forwarded"
    /// (rare for per-PR refs but git permits it without `--force`).
    Pushed { sha: Sha },
    /// The remote ref already pointed at exactly `sha` — git reported
    /// "up to date" and no transfer happened. Idempotent retry of a
    /// previously successful push.
    AlreadyAtTarget { sha: Sha },
    /// The remote ref exists at a different SHA. The push was rejected
    /// as non-fast-forward — a concurrent caller got there first. The
    /// PR/merge layer should treat this as a lost race; retrying as-is
    /// will not help.
    RefAlreadyExists { current_sha: Sha },
    /// Any other git failure (transport, auth, server-side rejection
    /// that isn't non-fast-forward, ...). `reason` is captured stderr,
    /// suitable for surfacing in logs.
    OtherGitError { reason: String },
}

/// Outcome of [`RepoPool::ensure_upstream_branch`] — a create-if-missing
/// for a branch ref on the template's upstream. Idempotent: a branch that
/// already exists is reported as [`EnsureBranchOutcome::AlreadyExists`]
/// (with its current tip) rather than an error, so a replay/retry that
/// re-runs the call converges.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnsureBranchOutcome {
    /// The branch did not exist and was created at `at` (the resolved
    /// base-ref tip).
    Created { branch: String, at: Sha },
    /// The branch already existed upstream, currently at `at`. No push
    /// happened.
    AlreadyExists { branch: String, at: Sha },
}

/// Finer classification of a *successful* `git push --porcelain` per-
/// ref line for [`RepoPool::push_retained_branch_to_remote`]. Unlike
/// the existing [`PushPorcelainStatus::Updated`], this preserves the
/// distinction between a brand-new ref (`*`) and a fast-forward of an
/// existing ref (` `) so the outer outcome can report `Pushed` either
/// way without conflating "we created it" with "we updated it".
#[derive(Debug, Clone, PartialEq, Eq)]
enum PushSuccessClass {
    /// `*` — a brand-new ref was created on the remote.
    NewRef,
    /// `=` — the remote ref was already at the SHA we pushed; no
    /// transfer happened. Equivalent to [`PushPorcelainStatus::UpToDate`].
    UpToDate,
    /// ` ` / `+` / `-` — the remote ref was updated. For a per-PR
    /// head ref this is unusual (the ref normally either doesn't exist
    /// or is at our SHA already) but git permits a fast-forward
    /// without `--force`, so we surface it as a successful push.
    Updated,
}

/// Scan `git push --porcelain` stdout from a *successful* push and
/// return the first per-ref status's class, or `None` if no per-ref
/// status line was emitted. Callers that get `None` fall back to
/// `ls-remote` to verify the post-state.
fn classify_push_porcelain_success(stdout: &str) -> Option<PushSuccessClass> {
    for line in stdout.lines() {
        // Same flag-character logic as `parse_push_porcelain_line`,
        // but we need the raw flag to distinguish `*` from ` ` /
        // `+` / `-`, which the existing parser collapses.
        let mut chars = line.chars();
        let Some(flag) = chars.next() else { continue };
        let Some(sep) = chars.next() else { continue };
        if !matches!(sep, '\t' | ' ') {
            continue;
        }
        return match flag {
            '*' => Some(PushSuccessClass::NewRef),
            '=' => Some(PushSuccessClass::UpToDate),
            ' ' | '+' | '-' => Some(PushSuccessClass::Updated),
            _ => continue,
        };
    }
    None
}

impl RepoPool {
    /// Construct a handle for the repo at umbrella directory `repo_dir`.
    /// No I/O. Equivalent to `Pool::open(repo_dir.parent()).repo(repo_dir.file_name())`
    /// but more direct when the caller already has the umbrella path.
    pub fn open(repo_dir: impl AsRef<Path>) -> Self {
        Self {
            root: repo_dir.as_ref().to_path_buf(),
        }
    }

    /// The repo's umbrella directory (`<pool>/<name>/`).
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// File-name component of this repo's umbrella dir, e.g. the `name`
    /// used in [`Pool::repo`]. Returns the lossy form for display.
    pub fn name(&self) -> String {
        self.root
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default()
    }

    /// True iff the repo has been initialized — the pool source repo
    /// (the mirror) exists.
    pub fn is_initialized(&self) -> bool {
        source_repo(&self.root).exists()
    }

    /// Initialize this repo: build the non-shallow bare mirror
    /// (`<repo_dir>/pool.git/`) for `branch` — or, when `branch` is `None`,
    /// for the branch the source's `HEAD` names (a source with none, such as
    /// an empty repository, is `UnresolvableRef`) — which holds the origin
    /// tips, the retained-WIP refs, and the durable merged ledger, and
    /// which fresh slots clone from and read views root in. Returns
    /// upstream's current tip of `branch`. Idempotent: on an existing pool
    /// it just ensures `branch` (see [`Self::ensure_branch`]).
    ///
    /// Refuses a pool directory in clone-pool's legacy two-repo layout (one
    /// holding a `template/` checkout or a `retained.git/` retain repo),
    /// building nothing and before touching the network: this version does
    /// not read that layout, and the error says to delete the directory and
    /// run `init` again to rebuild it. That error is a `CloneError::Other`,
    /// which [`CloneError::is_retryable`] reports as retryable, though no
    /// retry can clear it.
    ///
    /// For a source that is a non-bare checkout, its "default branch" is
    /// whichever branch is checked out there when `init` runs.
    pub fn init(&self, source_url: &str, branch: Option<&str>) -> Result<Sha, CloneError> {
        refuse_legacy_layout(&self.root)?;
        // Resolved before `ensure_pool_mirror` takes any lock: asking the
        // source for its default branch is a network round-trip.
        let default;
        let branch = match branch {
            Some(b) => b,
            None => {
                default = default_branch(source_url)?;
                &default
            }
        };
        ensure_pool_mirror(&self.root, source_url, branch).map(Sha::new)
    }

    /// Path to this repo's pool **source repo** — the non-shallow bare
    /// mirror (`pool.git/`). This is the object store fresh slots clone
    /// from and the read view roots in. Useful for diagnostics and test
    /// fixtures.
    pub fn source_path(&self) -> PathBuf {
        source_repo(&self.root)
    }

    /// Resolve `branch` to upstream's current tip, land that commit in the
    /// mirror, and return its SHA. Always asks origin: the mirror's own
    /// branch labels are never read back as the answer, so a branch
    /// deleted upstream is an error rather than its last recorded tip.
    /// The mirror must already exist.
    pub fn ensure_branch(&self, branch: &str) -> Result<Sha, CloneError> {
        ensure_branch(&self.root, branch).map(Sha::new)
    }

    /// Resolve a refspec against the pool source repo. Tries local
    /// `rev-parse` first, falls back to fetching from origin only when
    /// the ref name isn't known locally.
    ///
    /// **Staleness contract.** Returns a locally-known SHA when the ref
    /// already exists locally, even if origin has advanced past it. A
    /// branch name resolves to the mirror's label for it, which is set when
    /// the branch first lands and never advanced — so no call makes a later
    /// `resolve` of a branch name current. For upstream's current tip, use
    /// the SHA [`Self::ensure_branch`] returns.
    pub fn resolve(&self, refspec: impl AsRef<str>) -> Result<Sha, CloneError> {
        resolve_commit(&source_repo(&self.root), refspec.as_ref()).map(Sha::new)
    }

    /// Ensure a read-only worktree checked out at `branch`'s current tip
    /// exists under this repo's pool directory, and return its path.
    /// Idempotent: the first call creates the worktree; later calls
    /// fast-forward it to the current tip of `branch`. The worktree
    /// shares this repo's object store, so only its working tree costs
    /// disk. Intended for read-only consumers; it is not allocated,
    /// retained, or handed out as a writable clone.
    ///
    /// `branch`'s tip is resolved against origin, so the worktree reflects
    /// the real current upstream tip — not the mirror's local branch
    /// label, which the pool keeps present-but-not-current. Resolution
    /// ls-remotes origin for the authoritative sha and lands its objects
    /// with a sha-direct fetch, never advancing `refs/heads/*`, so it stays
    /// lock-free and race-safe against concurrent allocations.
    pub fn tip_worktree(&self, branch: &str) -> Result<PathBuf, CloneError> {
        tip_worktree(&self.root, branch)
    }

    /// Build (or refresh) the manager **read view** for `branch`, scoped
    /// to `owner_key`, and return its worktree path. A native detached
    /// worktree off the pool source repo — the non-shallow mirror — so
    /// it can `git show`/`diff` the branch tip **and** any retained or
    /// merged sha from one object store, with no advance knowledge of
    /// which sha.
    ///
    /// `owner_key` should uniquely identify the reading manager instance
    /// (e.g. `project+instance`) so concurrent readers get distinct
    /// worktrees (G9). Tip-resolve is non-fatal (G7): a deleted topic
    /// branch still yields a usable view for by-sha reads.
    ///
    /// Opening the view anchors the commit it checks out with its own
    /// retaining ref, using the same mechanism [`Self::retain_borrowed`]
    /// does — [`Self::remove_read_view`] and [`Self::prune_read_views`]
    /// release it, and a refresh replaces it rather than piling up a lease
    /// per tip the view has ever held. That lease covers only the
    /// checked-out commit: a reader that needs a *different* sha (say, one
    /// it only learned about via [`Self::reachable`]) to remain valid takes
    /// its own [`Self::retain_borrowed`] on that sha.
    pub fn read_worktree(&self, branch: &str, owner_key: &str) -> Result<PathBuf, CloneError> {
        read_worktree(&self.root, branch, owner_key)
    }

    /// Release the read view for `(branch, owner_key)` created by
    /// [`Self::read_worktree`]: deregister it from the pool source repo,
    /// delete the checkout, and drop the view's own retention lease on the
    /// commit it had checked out. A no-op if that view was never created
    /// (or was already released), so it is idempotent.
    ///
    /// Read views are otherwise retained per `(owner_key, branch)` for the
    /// life of the pool; call this when a reader (e.g. a completed project)
    /// is done so their checkouts don't accumulate. The worktree removal is
    /// serialized under the pool lock — safe against a concurrent
    /// `read_worktree` for a *different* owner, but must not overlap a
    /// concurrent `read_worktree` call for *this same* `(owner_key,
    /// branch)`, whether that call is still reading or is itself racing to
    /// (re)create the view: `read_worktree` releases the pool lock between
    /// finishing the checkout and writing its lease, so a `remove_read_view`
    /// that runs in that exact window can remove the fresh worktree and
    /// sweep the (still-empty) lease namespace *before* the racing
    /// `read_worktree` call writes into it — stranding that lease with no
    /// live view behind it until [`Self::prune_read_views`], which reclaims
    /// any such lease, next runs. The lease drop here takes the separate
    /// retain lock, after the pool lock is released.
    pub fn remove_read_view(&self, branch: &str, owner_key: &str) -> Result<(), CloneError> {
        let source = source_repo(&self.root);
        let worktree = read_worktree_path(&self.root, owner_key, branch);
        {
            let _lock = PoolLock::acquire(&self.root)?;
            if source.exists() && worktree.exists() {
                run_git(
                    &source,
                    &["worktree", "remove", "--force", &worktree.to_string_lossy()],
                )?;
            }
        }
        drop_retained_refs(&self.root, &read_view_lease_namespace(owner_key, branch))
            .map_err(CloneError::from)
    }

    /// Reclaim read views whose checkout directories vanished out-of-band
    /// (crash cleanup): runs `git worktree prune` on the pool source repo,
    /// dropping stale administrative registrations so they don't leak, and
    /// deletes every read-view lease with no live view behind it. Live read
    /// views (checkout present) and their leases are untouched.
    ///
    /// Stale leases are found from the leases themselves — each is keyed by
    /// the digest that also names its view's directory — against the set of
    /// live views, not from the registrations being pruned. So a lease a
    /// previous call failed to delete, after its registration was already
    /// gone, is still found and reclaimed by the next call, and all stale
    /// leases go in one atomic transaction.
    ///
    /// Runs under the pool lock, taking the retain lock inside it (the one
    /// place the two nest, always in that order; no code takes the pool lock
    /// while holding the retain lock). Holding the pool lock throughout
    /// keeps [`Self::read_worktree`] from registering a view between the
    /// live-set snapshot and the lease deletion, so a view reopened
    /// concurrently never has its fresh lease swept.
    pub fn prune_read_views(&self) -> Result<(), CloneError> {
        let source = source_repo(&self.root);
        if !source.exists() {
            return Ok(());
        }
        let _pool = PoolLock::acquire(&self.root)?;
        run_git(&source, &["worktree", "prune"])?;
        let live = live_read_view_digests(&source)?;
        let _retain = PoolLock::acquire_retain(&self.root)?;
        let prefix = refname::wip_prefix(READ_VIEW_LEASE_NAMESPACE)?;
        let stale: Vec<String> = list_refs(&source, "%(refname)", &prefix)?
            .into_iter()
            .filter(|r| {
                r.strip_prefix(&prefix)
                    .and_then(|rest| rest.split_once(",/"))
                    .map(|(digest, _)| is_read_view_digest(digest) && !live.contains(digest))
                    .unwrap_or(false)
            })
            .collect();
        reftxn::delete_refs(&source, &stale).map_err(CloneError::from)
    }

    /// Record `sha` in the durable merged-sha ledger
    /// (`refs/retained/merged/<sha>`). The write-through record of a
    /// merge result: written on every successful merge, never
    /// auto-dropped, and idempotent under replay (G3, INV-4). If `sha` is
    /// not yet in the pool (a GitHub-created merge oid), it is sha-direct
    /// fetched from origin first (G4); a sha that can't be landed fails
    /// loudly rather than leaving a dangling ledger ref. Errors if this
    /// repo hasn't been [`Self::init`]-ed yet.
    pub fn record_merged(&self, sha: &Sha) -> Result<(), CloneError> {
        record_merged(&self.root, sha.as_str())
    }

    /// Anchor an already-retained `sha` under `namespace` (G5): create a
    /// ref under `namespace`'s encoded prefix (see [`refname::wip_ref`])
    /// so a dependent job holds its own ref on a base a sibling produced,
    /// surviving the producer's teardown drop. `Ok(true)` if anchored,
    /// `Ok(false)` if the object isn't present (a precondition violation —
    /// the base was never retained). Unlike [`Self::retain_commits`],
    /// it transfers no objects and needs no working clone.
    pub fn retain_borrowed(&self, namespace: &str, sha: &Sha) -> Result<bool, CloneError> {
        check_caller_namespace(namespace)?;
        retain_borrowed(&self.root, namespace, sha.as_str())
    }

    /// Classify whether `sha` is durably retained in this pool. Consults
    /// the retention ledger (G10): [`Reachable::Held`] means a
    /// `refs/retained/merged/<sha>` ledger entry or a retained WIP anchor
    /// points directly at the sha, so a read worktree can `git show` it and
    /// a GC preserves it. It checks exact retention, not bare object
    /// presence or ancestry: a sha that is merely an ancestor of a retained
    /// ref, or a dangling object no ref anchors (e.g. one whose only
    /// retained namespace was dropped), is [`Reachable::NotHeld`]. Takes no
    /// locks and mutates nothing. `NotHeld` means a read view naming the
    /// sha is not guaranteed to resolve it; treat it as permanently
    /// unavailable (non-retryable), not a transient transport error.
    ///
    /// The ledger check is a direct lookup on `sha`'s own ledger ref name
    /// ([`ref_exists_at`]) — the merged namespace never prunes, so its cost
    /// must not grow with how much has ever been merged. The WIP check
    /// still lists every ref under [`refname::WIP_PREFIX`] ([`ref_exists_for`]):
    /// `sha`'s namespace isn't known here, and that namespace scan is
    /// small only as long as callers drop each namespace at teardown: it
    /// grows with retained-but-undropped work, not with history, and nothing
    /// enforces a bound. That scan is kept deliberately over a per-sha index
    /// of which namespaces hold what, which would add a structure to keep
    /// consistent for a cost callers control.
    ///
    /// # Errors
    ///
    /// Returns `Err` when the retention ledger cannot be queried — a
    /// malformed repo config, a permissions problem, a killed subprocess —
    /// so a caller can distinguish "could not tell" from "confirmed gone".
    pub fn reachable(&self, sha: &Sha) -> Result<Reachable, CloneError> {
        let source = source_repo(&self.root);
        if !source.exists() {
            return Ok(Reachable::NotHeld);
        }
        if ref_exists_at(&source, &refname::merged_ref(sha.as_str()))? {
            return Ok(Reachable::Held);
        }
        if ref_exists_for(&source, sha.as_str(), refname::WIP_PREFIX)? {
            return Ok(Reachable::Held);
        }
        Ok(Reachable::NotHeld)
    }

    /// Allocate a clone at `dest` checked out to `base_commit`. Tries
    /// recycled slots, then the retain repo, then a fresh mirror clone.
    ///
    /// A `base_commit` shaped like an *abbreviated* sha is checked against
    /// origin first, since a branch origin advertises under that name takes
    /// precedence over the prefix: allocating an abbreviated sha therefore
    /// needs origin reachable, even one that lives only in the pool. A full
    /// sha needs no such check.
    /// Returns an owned handle; dropping it without releasing leaves an
    /// allocation record that [`RepoPool::reclaim_orphans_in`] will recover.
    pub fn allocate(
        &self,
        dest: &Path,
        base_commit: impl AsRef<str>,
    ) -> Result<AllocatedClone, CloneError> {
        allocate(&self.root, dest, base_commit.as_ref())?;
        Ok(AllocatedClone {
            path: dest.to_path_buf(),
            repo_root: self.root.clone(),
        })
    }

    /// Reconstruct an [`AllocatedClone`] handle for a clone that was
    /// previously allocated from this repo pool.
    ///
    /// Use this when the original handle was lost (e.g. you persisted
    /// the clone path to a database and want to operate on it later,
    /// or your CLI receives the path as an argument).
    ///
    /// Validates that `clone_dir` corresponds to an allocation record
    /// in this pool: the path must exist, be a directory, contain a
    /// `.git` entry (any kind: subdir for normal repos, gitfile for
    /// worktrees), and have a matching allocation record under
    /// `<repo_dir>/allocated/`. Returns `NotFound` if any of those
    /// conditions fails — adopting a path the pool never allocated is
    /// almost certainly a bug, and the handle's destructive methods
    /// (`discard_changes`, `reset_to`) would otherwise blast an
    /// unrelated directory.
    ///
    /// Paths are lexically normalized before hashing the record key,
    /// so relative vs absolute, dot-prefix, trailing slash, and `..`
    /// variants all map to the same slot id (see [`normalize_path`]).
    /// Symlinks are *not* resolved — distinct paths that point through
    /// symlinks to the same directory still mismatch.
    pub fn adopt(&self, clone_dir: impl AsRef<Path>) -> Result<AllocatedClone, CloneError> {
        let path = clone_dir.as_ref().to_path_buf();
        if !path.exists() {
            return Err(CloneError::Other(io::Error::new(
                io::ErrorKind::NotFound,
                format!("adopt: path {} does not exist", path.display()),
            )));
        }
        if !path.is_dir() {
            return Err(CloneError::Other(io::Error::new(
                io::ErrorKind::NotFound,
                format!("adopt: path {} is not a directory", path.display()),
            )));
        }
        if !path.join(".git").exists() {
            return Err(CloneError::Other(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "adopt: {} does not contain a .git entry (not a git repo)",
                    path.display()
                ),
            )));
        }
        let alloc_dir = allocated_dir(&self.root);
        let record_path = alloc_dir.join(format!("{}.json", slot_id_for(&path)));
        if !record_path.exists() {
            return Err(CloneError::Other(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "adopt: no allocation record for {} in pool {} \
                     (was it allocated from this pool? path identity \
                     matters — relative vs absolute, symlink resolution, \
                     and trailing slashes all produce distinct records)",
                    path.display(),
                    self.root.display()
                ),
            )));
        }
        Ok(AllocatedClone {
            path,
            repo_root: self.root.clone(),
        })
    }

    /// Retain `commits` in the pool's mirror under `namespace`, so they
    /// survive `release`. Commits absent from `clone` are silently
    /// skipped (best-effort against a stale retain list). Errors if this
    /// repo hasn't been [`Self::init`]-ed yet.
    pub fn retain_commits(
        &self,
        clone: &AllocatedClone,
        namespace: &str,
        commits: &[Sha],
    ) -> Result<(), CloneError> {
        check_caller_namespace(namespace)?;
        retain_commits(&clone.path, &self.root, namespace, commits).map_err(CloneError::from)
    }

    /// Drop every retained ref under `namespace`'s encoded prefix (see
    /// [`refname::wip_prefix`]) in one atomic transaction: every ref goes,
    /// or `Err` and none do. Idempotent when there is nothing to drop. Use
    /// at job teardown to reclaim retained objects.
    pub fn drop_retained(&self, namespace: &str) -> Result<(), CloneError> {
        check_caller_namespace(namespace)?;
        drop_retained_refs(&self.root, namespace).map_err(CloneError::from)
    }

    /// Stage a retained commit into an existing clone by fetching it
    /// directly from this pool's retain repo.
    ///
    /// Use when a caller (e.g. council driving a rebase iteration)
    /// holds a working clone that was allocated at the new merge
    /// target but also needs an *earlier in-flight* artifact — a
    /// commit that lives only in the retain repo because it has not
    /// yet been merged to the bare upstream. Without this call the
    /// working clone's object DB cannot reach that artifact, so
    /// operations naming it (`git cherry-pick`, `git show`, `git diff`)
    /// fail even though the SHA is correct.
    ///
    /// The fetch is SHA-direct (no `refs/retained/**` is created in
    /// the clone); the object lands under `FETCH_HEAD` and is
    /// reachable by SHA from then on. Callers that need the commit
    /// to survive a checkout/reset should pin it themselves (branch,
    /// tag, or `reset --hard`).
    ///
    /// Returns:
    /// - `Ok(true)` — the commit is now reachable in the clone.
    /// - `Ok(false)` — the retain repo does not have the commit (or
    ///   the retain repo does not exist). Treat as a precondition
    ///   violation: the commit should have been [`Self::retain_commits`]'d
    ///   before this call. Not retryable in the same sense as a
    ///   transport error — re-fetching cannot conjure the object.
    /// - `Err(CloneError)` — a real fetch failure (transport, lock,
    ///   corruption). Subject to [`CloneError::is_retryable`].
    ///
    /// The clone handle ties the operation to a pool-owned working
    /// directory at the type level (Rule 4: newtype discipline). The
    /// caller is still responsible for exclusive access — concurrent
    /// writers on the same clone are unsafe regardless of pool
    /// ownership.
    ///
    /// See also [`AllocatedClone::stage_retained_commit`] for the
    /// same operation as a method on the handle.
    pub fn stage_retained_commit(
        &self,
        clone: &AllocatedClone,
        commit: &Sha,
    ) -> Result<bool, CloneError> {
        try_fetch_retain_only_commit_into(&self.root, &clone.path, commit.as_str())
            .map_err(CloneError::from)
    }

    /// Returns `Ok(true)` iff the pool's retain repo holds the object
    /// for `commit`. Pure read; takes no locks; creates no refs;
    /// mutates nothing. Returns `Ok(false)` if the retain repo does
    /// not exist (no commit has ever been retained for this pool).
    ///
    /// Use when a caller needs to test retain reachability without
    /// performing the side-effectful fetch [`Self::stage_retained_commit`]
    /// would do (e.g. council's `validate_starting_refs` checking that
    /// a manager-supplied sha is known before accepting it).
    pub fn retain_has_commit(&self, commit: &Sha) -> Result<bool, CloneError> {
        let retain_repo = source_repo(&self.root);
        if !retain_repo.exists() {
            return Ok(false);
        }
        has_commit(&retain_repo, commit.as_str()).map_err(CloneError::from)
    }

    /// Whether the ref anchoring `sha` under `namespace` (see
    /// [`refname::wip_ref`]) exists in this pool's retain target. Pure
    /// read; takes no locks; creates no refs; mutates nothing. Returns
    /// `Ok(false)` if the retain target does not exist, or if `namespace`
    /// holds no ref at `sha`.
    ///
    /// Both `namespace` and `sha` are known here, so this is a direct
    /// lookup on the one ref name that combination would anchor
    /// ([`ref_exists_at`]) rather than a listing — its cost does not grow
    /// with the number of refs `namespace` holds.
    ///
    /// Distinct from [`Self::retain_has_commit`], which reports bare object
    /// presence anywhere in the retain target regardless of which namespace
    /// (if any) anchors it. This restricts the question to one namespace, so a
    /// caller can confirm a sha is held *by that namespace specifically* — for
    /// instance, that a proposed base belongs to the retaining scope it claims,
    /// rather than merely lingering as an object some other scope retained.
    pub fn retain_reachable_in_namespace(
        &self,
        namespace: &str,
        sha: &Sha,
    ) -> Result<bool, CloneError> {
        check_caller_namespace(namespace)?;
        let retain_repo = source_repo(&self.root);
        if !retain_repo.exists() {
            return Ok(false);
        }
        let refname = refname::wip_ref(namespace, sha.as_str())?;
        ref_exists_at(&retain_repo, &refname).map_err(CloneError::from)
    }

    /// GitHub-style pre-merge check: snapshot upstream's current SHA for
    /// `target_branch` and report whether `sha` would land as a fast-
    /// forward. `sha` must be reachable from the retain repo (typically
    /// because [`Self::retain_commits`] was previously called for it).
    ///
    /// The result is advisory only — upstream may move between this call
    /// and [`Self::push_retained_to_upstream`]. The push uses a
    /// compare-and-swap (`--force-with-lease`) so concurrent merges are
    /// rejected rather than overwritten; pass `target_at` from this
    /// result as the push's `expected_target_at` argument.
    ///
    /// **Concurrency.** This temporarily fetches the upstream tip's
    /// objects into the retain repo to run an ancestry check. It does
    /// *not* take the retain lock — that lock guards structural ref
    /// mutation ([`Self::retain_commits`] / [`Self::drop_retained`]) and
    /// must never be held across the network fetch this performs. The
    /// object writes are concurrency-safe via git's object database, and
    /// ancestry is computed against explicit SHAs (not `FETCH_HEAD`), so
    /// a concurrent retain write cannot perturb the result.
    pub fn preflight_push_retained(
        &self,
        sha: &Sha,
        target_branch: &str,
    ) -> Result<PreflightResult, CloneError> {
        let upstream_url = template_origin_url(&self.root)?;
        let retain_repo = source_repo(&self.root);
        if !retain_repo.exists() || !has_commit(&retain_repo, sha.as_str())? {
            return Err(CloneError::Other(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "sha {sha} not present in retain repo for pool {}",
                    self.root.display()
                ),
            )));
        }
        let target_at = ls_remote_branch(&upstream_url, target_branch)?.map(Sha::new);
        let (fast_forward_ok, already_at_tip) = match &target_at {
            None => (None, false),
            Some(t) if t == sha => (Some(true), true),
            Some(t) => {
                // Ancestry check needs both `t` and `sha` in a single
                // git repo. The retain repo already has `sha`; we fetch
                // `t` into it temporarily. This lands transient objects
                // in the retain repo without taking the retain lock —
                // git's per-repo file locking keeps this safe against a
                // concurrent retain_commits, and `fetch_sha_into`
                // suppresses FETCH_HEAD so it leaves no shared-pseudo-ref
                // side effect.
                fetch_sha_into(&retain_repo, &upstream_url, t.as_str())?;
                let is_anc = is_ancestor_in(&retain_repo, t.as_str(), sha.as_str())?;
                (Some(is_anc), false)
            }
        };
        Ok(PreflightResult {
            target_at,
            fast_forward_ok,
            already_at_tip,
        })
    }

    /// Atomic apply: push `sha` upstream as `target_branch`, but only if
    /// upstream's `target_branch` is currently at `expected_target_at`
    /// (a compare-and-swap via `git push --force-with-lease`). On a
    /// stale lease, returns [`PushOutcome::LeaseStale`] with the current
    /// upstream SHA so the caller can re-preflight and retry.
    ///
    /// Pushes directly from the retain repo to the template's `origin`
    /// remote — no working clone is allocated and the template itself is
    /// not mutated. It reads (does not structurally mutate) the retain
    /// repo and so does not take the retain lock; reading concurrently
    /// with a retain write is safe via git's object database, and the
    /// network push must never run under a held lock.
    ///
    /// **Retry policy.** No internal retry. Callers that loop on
    /// `LeaseStale` should bound their attempt count and apply backoff;
    /// under continuous merge contention an unlucky retrier can be
    /// starved by newer arrivals even though no livelock exists (every
    /// successful push monotonically advances the branch, and every
    /// failed retry terminates with `NotFastForward` once divergence
    /// makes FF impossible).
    ///
    /// **See also.** For *creating* a per-PR-head ref on an arbitrary
    /// remote (where the target branch is not yet expected to exist
    /// and a lease check would just fail with `TargetBranchMissing`),
    /// use [`Self::push_retained_branch_to_remote`] instead.
    pub fn push_retained_to_upstream(
        &self,
        sha: &Sha,
        target_branch: &str,
        expected_target_at: &Sha,
    ) -> Result<PushOutcome, CloneError> {
        let upstream_url = template_origin_url(&self.root)?;
        let retain_repo = source_repo(&self.root);
        if !retain_repo.exists() || !has_commit(&retain_repo, sha.as_str())? {
            return Err(CloneError::Other(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "sha {sha} not present in retain repo for pool {}",
                    self.root.display()
                ),
            )));
        }
        // Short-circuit AlreadyAtTip without touching the network beyond
        // the lease check: read upstream's current view first.
        let current_tip = ls_remote_branch(&upstream_url, target_branch)?;
        match current_tip.as_deref() {
            None => return Ok(PushOutcome::TargetBranchMissing),
            Some(t) if t == sha.as_str() => {
                return Ok(PushOutcome::AlreadyAtTip {
                    tip: Sha::new(t.to_string()),
                });
            }
            Some(t) if t != expected_target_at.as_str() => {
                return Ok(PushOutcome::LeaseStale {
                    current_tip: Sha::new(t.to_string()),
                    expected: expected_target_at.clone(),
                });
            }
            _ => {}
        }
        // Lease matches: the current tip == `expected_target_at`. Enforce
        // fast-forward ourselves rather than relying on the upstream to
        // reject it. `--force-with-lease` *forces* the update once the lease
        // matches, so against an unprotected branch a non-descendant `sha`
        // would silently rewind the branch to unrelated history. A merge
        // primitive must never do that: verify `expected_target_at` is an
        // ancestor of `sha` and report `NotFastForward` otherwise. (The
        // forced push that follows is then always a genuine fast-forward;
        // the lease still guards against a concurrent tip move, surfacing as
        // `LeaseStale`.) Mirrors `preflight_push_retained`'s ancestry check,
        // but here it is authoritative rather than advisory.
        fetch_sha_into(&retain_repo, &upstream_url, expected_target_at.as_str())?;
        if !is_ancestor_in(&retain_repo, expected_target_at.as_str(), sha.as_str())? {
            return Ok(PushOutcome::NotFastForward {
                current_tip: expected_target_at.clone(),
            });
        }
        // Fast-forward confirmed; attempt the push.
        let refspec = format!("{}:refs/heads/{target_branch}", sha.as_str());
        let lease = format!("refs/heads/{target_branch}:{}", expected_target_at.as_str());
        let out = Command::new("git")
            .args([
                "push",
                "--porcelain",
                "--no-verify",
                &format!("--force-with-lease={lease}"),
                &upstream_url,
                &refspec,
            ])
            .current_dir(&retain_repo)
            .output()?;
        if out.status.success() {
            return Ok(PushOutcome::Pushed {
                merged_sha: sha.clone(),
                previous_tip: expected_target_at.clone(),
            });
        }
        // Failure classification uses `--porcelain`'s structured per-ref
        // output rather than human-facing stderr. Each ref pushed (or
        // rejected) emits one stdout line:
        //
        //   <flag> <from>:<to> <summary> (<reason>)
        //
        // where `<flag>` is `!` (rejected), `+` (forced update), `*`
        // (new ref), `-` (deletion), `=` (up to date), or space
        // (regular fast-forward). `<reason>` — when present — is a
        // stable, machine-readable code: `stale info`, `non-fast-forward`,
        // `fetch first`, `remote rejected`, etc. We push exactly one
        // refspec, so we expect at most one matching line.
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        match classify_push_porcelain(&stdout) {
            PushFailureClass::LeaseStale => {
                // Lease matched at our read but git's own pre-push lease
                // check saw something else — re-read and surface
                // upstream's current tip.
                let now_at = ls_remote_branch(&upstream_url, target_branch)?
                    .map(Sha::new)
                    .unwrap_or_else(|| expected_target_at.clone());
                Ok(PushOutcome::LeaseStale {
                    current_tip: now_at,
                    expected: expected_target_at.clone(),
                })
            }
            PushFailureClass::NotFastForward => {
                let now_at = ls_remote_branch(&upstream_url, target_branch)?
                    .map(Sha::new)
                    .unwrap_or_else(|| expected_target_at.clone());
                Ok(PushOutcome::NotFastForward {
                    current_tip: now_at,
                })
            }
            class @ (PushFailureClass::OtherRejection { .. } | PushFailureClass::NoRejection) => {
                // Lost-response idempotency: if the push actually
                // succeeded upstream but git's local process died
                // before reporting success (network blip, signal,
                // etc.), upstream is now at `sha`. A naive retry would
                // see `LeaseStale` and the caller would think they
                // need to re-merge. Catch that here.
                if let Some(now_at) = ls_remote_branch(&upstream_url, target_branch)? {
                    if now_at == sha.as_str() {
                        return Ok(PushOutcome::Pushed {
                            merged_sha: sha.clone(),
                            previous_tip: expected_target_at.clone(),
                        });
                    }
                }
                let reason = match class {
                    PushFailureClass::OtherRejection { reason: Some(code) } => {
                        format!("rejected ({code}); stderr: {}", stderr.trim())
                    }
                    PushFailureClass::OtherRejection { reason: None } => {
                        format!("rejected; stderr: {}", stderr.trim())
                    }
                    _ => stderr.trim().to_string(),
                };
                Ok(PushOutcome::OtherGitError { reason })
            }
        }
    }

    /// Push a retained SHA to an arbitrary remote URL as
    /// `refs/heads/<target_branch>`, *without* requiring the target ref
    /// to pre-exist. Companion to [`Self::push_retained_to_upstream`]:
    /// use that one to fast-forward an existing branch under a CAS
    /// lease, use this one to *create* a per-PR-head branch (or
    /// idempotently re-publish one) on a remote the pool isn't
    /// otherwise tracking.
    ///
    /// **When to use which.** `push_retained_to_upstream` is the right
    /// primitive for the FF-onto-existing-default-branch workflow that
    /// a merge backend uses to land work: it `ls-remote`s the target,
    /// preflights ancestry, and pushes with `--force-with-lease`.
    /// `push_retained_branch_to_remote` is the right primitive when
    /// the target ref is *not yet expected to exist* — e.g. the GitHub
    /// PR backend wants to publish a per-PR head ref on a fork so the
    /// PR can be opened against it. Pre-checking `ls-remote` would
    /// just fail with "branch missing" in that flow.
    ///
    /// **No lease, no force.** This uses a plain non-force `git push`.
    /// If the target ref already exists at a different SHA on the
    /// remote, the push is rejected as non-fast-forward and the call
    /// returns [`RemotePushOutcome::RefAlreadyExists`] with the
    /// remote's current SHA — letting the caller distinguish "we
    /// created the branch" from "a concurrent caller got there first"
    /// (replay safety, important for at-least-once retries).
    ///
    /// **Idempotent retry.** If the remote ref already points at
    /// exactly `sha` (because a prior call succeeded but the
    /// connection dropped before reporting success), git reports "up
    /// to date" and we return [`RemotePushOutcome::AlreadyAtTarget`].
    /// Callers can treat that as success.
    ///
    /// **Error contract.** Returns `Err(CloneError::Other)` only for
    /// preconditions (`sha` not present in the retain repo, retain
    /// repo missing) and unrecoverable I/O. All git-side outcomes —
    /// success, idempotent re-push, lost race, and transport/auth/
    /// server-side errors — are returned as `Ok(RemotePushOutcome)`.
    ///
    /// **Concurrency.** Reads (does not structurally mutate) the
    /// retain repo, so does not take the retain lock; the network
    /// push must never run under a held lock anyway.
    pub fn push_retained_branch_to_remote(
        &self,
        sha: &Sha,
        remote_url: &str,
        target_branch: &str,
    ) -> Result<RemotePushOutcome, CloneError> {
        self.push_retained_branch_to_remote_inner(sha, remote_url, target_branch, false)
    }

    /// Push a retained SHA to an arbitrary remote URL as
    /// `refs/heads/<target_branch>`, *advancing* the branch to `sha`
    /// even when it already points somewhere else. Force-push companion
    /// to [`Self::push_retained_branch_to_remote`].
    ///
    /// **When to use which.** The non-force
    /// [`Self::push_retained_branch_to_remote`] treats a pre-existing
    /// ref at a different SHA as a lost race
    /// ([`RemotePushOutcome::RefAlreadyExists`]) — the right shape when
    /// the ref is created once and a second writer means a conflict.
    /// This variant is for a stable, single-writer, job-scoped head ref
    /// that one publisher re-pushes each iteration as its head commit
    /// changes: the first push creates the branch, later pushes move it
    /// to the new head. A non-force push would reject those later
    /// pushes as non-fast-forward; the `+` refspec here overwrites the
    /// branch instead.
    ///
    /// **Force semantics.** Pushes with a `+{sha}:refs/heads/{branch}`
    /// refspec, so a non-fast-forward update is permitted rather than
    /// rejected. A rejection therefore reflects a server-side rule
    /// (protected branch, hook, permissions) and is surfaced as
    /// [`RemotePushOutcome::OtherGitError`]; this method never returns
    /// `RefAlreadyExists`, since an intentional overwrite has no
    /// "a concurrent caller got there first" meaning.
    ///
    /// **Outcomes.** A push that creates the branch, or advances it
    /// from another SHA, returns [`RemotePushOutcome::Pushed`]. A
    /// re-push of a branch already at exactly `sha` returns
    /// [`RemotePushOutcome::AlreadyAtTarget`] (idempotent). Any
    /// transport, auth, or server-side rejection returns
    /// [`RemotePushOutcome::OtherGitError`] — as with the non-force
    /// method, auth-vs-network is not parsed out of stderr.
    ///
    /// **Error contract.** Returns `Err(CloneError::Other)` only for
    /// preconditions (`sha` not present in the retain repo, retain
    /// repo missing) and unrecoverable I/O. All git-side outcomes are
    /// returned as `Ok(RemotePushOutcome)`.
    ///
    /// **Concurrency.** Reads (does not structurally mutate) the
    /// retain repo, so does not take the retain lock; the network
    /// push must never run under a held lock anyway.
    pub fn force_push_retained_branch_to_remote(
        &self,
        sha: &Sha,
        remote_url: &str,
        target_branch: &str,
    ) -> Result<RemotePushOutcome, CloneError> {
        self.push_retained_branch_to_remote_inner(sha, remote_url, target_branch, true)
    }

    /// Shared body of [`Self::push_retained_branch_to_remote`] and
    /// [`Self::force_push_retained_branch_to_remote`].
    ///
    /// `force` controls the two places the two variants diverge: it
    /// prepends `+` to the refspec (so git permits a non-fast-forward
    /// update), and it decides how a porcelain non-fast-forward
    /// rejection is mapped. With `force` set the refspec already
    /// overrides non-FF, so any rejection is server-side and becomes
    /// [`RemotePushOutcome::OtherGitError`]; without it, a non-FF
    /// rejection means the ref exists at a different SHA, which is read
    /// back via `ls-remote` and reported as
    /// [`RemotePushOutcome::RefAlreadyExists`]. Everything else —
    /// preconditions, porcelain success classification, and the
    /// lost-response idempotency reads — is identical.
    fn push_retained_branch_to_remote_inner(
        &self,
        sha: &Sha,
        remote_url: &str,
        target_branch: &str,
        force: bool,
    ) -> Result<RemotePushOutcome, CloneError> {
        let retain_repo = source_repo(&self.root);
        if !retain_repo.exists() || !has_commit(&retain_repo, sha.as_str())? {
            return Err(CloneError::Other(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "sha {sha} not present in retain repo for pool {}",
                    self.root.display()
                ),
            )));
        }
        let force_prefix = if force { "+" } else { "" };
        let refspec = format!("{force_prefix}{}:refs/heads/{target_branch}", sha.as_str());
        let out = Command::new("git")
            .args(["push", "--porcelain", "--no-verify", remote_url, &refspec])
            .current_dir(&retain_repo)
            .output()?;
        let stdout = String::from_utf8_lossy(&out.stdout);
        let stderr = String::from_utf8_lossy(&out.stderr);
        if out.status.success() {
            // Disambiguate via the porcelain flag. `*` = new ref
            // created (the common PR-head case); `=` = ref was
            // already at our SHA (idempotent re-push); ` `/`+`/`-` =
            // ref existed and was advanced (the per-iteration head
            // move under `force`). If porcelain emitted no per-ref
            // line (older git, transport quirk), fall back to a single
            // `ls-remote` to verify the post-state.
            return Ok(match classify_push_porcelain_success(&stdout) {
                Some(PushSuccessClass::NewRef | PushSuccessClass::Updated) => {
                    RemotePushOutcome::Pushed { sha: sha.clone() }
                }
                Some(PushSuccessClass::UpToDate) => {
                    RemotePushOutcome::AlreadyAtTarget { sha: sha.clone() }
                }
                None => match ls_remote_branch(remote_url, target_branch)? {
                    Some(remote_sha) if remote_sha == sha.as_str() => {
                        RemotePushOutcome::Pushed { sha: sha.clone() }
                    }
                    _ => RemotePushOutcome::OtherGitError {
                        reason: format!(
                            "push exited 0 but porcelain and ls-remote disagree; \
                             stdout: {} stderr: {}",
                            stdout.trim(),
                            stderr.trim()
                        ),
                    },
                },
            });
        }
        // Push failed. For a non-force push a non-FF rejection is the
        // canonical "ref already exists at a different SHA" signal —
        // disambiguate via `ls-remote` so the caller gets the current
        // remote SHA (the concurrent winner). A `+` refspec already
        // overrides non-FF, so a rejection there is server-side and is
        // lumped with the rest. Anything else (auth, transport, server
        // rejection) is surfaced as `OtherGitError` — we deliberately
        // do *not* attempt to parse auth-vs-network out of stderr,
        // matching the existing primitive's lumping.
        match classify_push_porcelain(&stdout) {
            PushFailureClass::NotFastForward if !force => {
                // If we can read the current SHA, return it;
                // otherwise the push raced with a deletion and we
                // surface a plain `OtherGitError`.
                match ls_remote_branch(remote_url, target_branch)? {
                    Some(current) if current == sha.as_str() => {
                        // Lost-response idempotency: push reported
                        // non-FF but the remote is already at our
                        // SHA. A prior attempt landed before the
                        // server's reject reached us.
                        Ok(RemotePushOutcome::AlreadyAtTarget { sha: sha.clone() })
                    }
                    Some(current) => Ok(RemotePushOutcome::RefAlreadyExists {
                        current_sha: Sha::new(current),
                    }),
                    None => Ok(RemotePushOutcome::OtherGitError {
                        reason: format!(
                            "push rejected as non-fast-forward but ls-remote \
                             reports no such branch; stderr: {}",
                            stderr.trim()
                        ),
                    }),
                }
            }
            // For a `force` push a non-FF reason should not arise (the
            // `+` refspec overrides it); `LeaseStale` cannot arise
            // without `--force-with-lease`. If a future git emits
            // either spuriously we fall through to `OtherGitError`
            // rather than misclassify.
            class @ (PushFailureClass::NotFastForward
            | PushFailureClass::LeaseStale
            | PushFailureClass::OtherRejection { .. }
            | PushFailureClass::NoRejection) => {
                // Lost-response idempotency for the non-classified
                // failure paths: if the push actually landed but git
                // died before reporting success, the remote is at
                // our SHA. Check before falling through to error.
                if let Some(current) = ls_remote_branch(remote_url, target_branch)? {
                    if current == sha.as_str() {
                        return Ok(RemotePushOutcome::AlreadyAtTarget { sha: sha.clone() });
                    }
                }
                let reason = match class {
                    PushFailureClass::OtherRejection { reason: Some(code) } => {
                        format!("rejected ({code}); stderr: {}", stderr.trim())
                    }
                    PushFailureClass::OtherRejection { reason: None } => {
                        format!("rejected; stderr: {}", stderr.trim())
                    }
                    _ => stderr.trim().to_string(),
                };
                Ok(RemotePushOutcome::OtherGitError { reason })
            }
        }
    }

    /// Read the current upstream tip of `branch` (the template's `origin`),
    /// or `None` if the branch does not exist upstream. Pure read
    /// (`git ls-remote`); takes no locks, mutates nothing. Use to resolve a
    /// topic branch's live tip — e.g. when integrating it into another
    /// branch — without going through the staler template label.
    pub fn upstream_tip(&self, branch: &str) -> Result<Option<Sha>, CloneError> {
        let upstream_url = template_origin_url(&self.root)?;
        Ok(ls_remote_branch(&upstream_url, branch)?.map(Sha::new))
    }

    /// Create `branch` on the template's upstream at `base_ref`'s current
    /// tip if it does not already exist. Idempotent: an existing branch is
    /// reported as [`EnsureBranchOutcome::AlreadyExists`] (with its current
    /// tip) and no push happens.
    ///
    /// This is the primitive behind lazy topic-branch creation: a PR job
    /// that targets a not-yet-existing branch creates it here, rooted at the
    /// repo's default branch. `base_ref` is resolved against the upstream
    /// (`ls-remote`), so the branch is rooted at the *live* base tip, not a
    /// stale template label.
    ///
    /// The create push is plain (no `--force`): if a concurrent caller
    /// created the branch between the existence probe and the push, the push
    /// is rejected and we re-read, converging on `AlreadyExists`. The new
    /// ref points at an existing upstream commit (the base tip), so no new
    /// objects are transferred — only a ref is written.
    ///
    /// **Concurrency.** Reads/writes the template's object DB to stage the
    /// base tip; does not take the retain lock (the retain repo is not
    /// involved). The network push must never run under a held lock, and
    /// none is taken here.
    pub fn ensure_upstream_branch(
        &self,
        branch: &str,
        base_ref: &str,
    ) -> Result<EnsureBranchOutcome, CloneError> {
        let upstream_url = template_origin_url(&self.root)?;
        // Already present? Idempotent no-op.
        if let Some(at) = ls_remote_branch(&upstream_url, branch)? {
            return Ok(EnsureBranchOutcome::AlreadyExists {
                branch: branch.to_string(),
                at: Sha::new(at),
            });
        }
        // Resolve the base ref's live upstream tip — the root for the new branch.
        let base_sha = ls_remote_branch(&upstream_url, base_ref)?.ok_or_else(|| {
            CloneError::Other(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "base branch {base_ref} not found on upstream for pool {}",
                    self.root.display()
                ),
            ))
        })?;
        // Bring the base tip into the mirror's odb so the create push has
        // the object to advertise, then create the ref upstream.
        let template = source_repo(&self.root);
        fetch_sha_into(&template, &upstream_url, &base_sha)?;
        let refspec = format!("{base_sha}:refs/heads/{branch}");
        let out = run_git_logged(
            Command::new("git").current_dir(&template).args([
                "push",
                "--porcelain",
                "--no-verify",
                &upstream_url,
                &refspec,
            ]),
            "ensure_upstream_branch",
            Some(&template),
        )?;
        if out.status.success() {
            return Ok(EnsureBranchOutcome::Created {
                branch: branch.to_string(),
                at: Sha::new(base_sha),
            });
        }
        // The push lost a race (or the ref appeared concurrently). Re-read:
        // if the branch now exists, that is success-by-convergence.
        if let Some(at) = ls_remote_branch(&upstream_url, branch)? {
            return Ok(EnsureBranchOutcome::AlreadyExists {
                branch: branch.to_string(),
                at: Sha::new(at),
            });
        }
        Err(CloneError::Other(io::Error::other(format!(
            "failed to create branch {branch} at {base_sha} on {upstream_url}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))))
    }

    /// Recycle clones whose owner PID is dead **and** whose destination
    /// lies within `scope`. Returns the number of in-scope dead-PID
    /// records processed.
    ///
    /// There is intentionally no "reclaim everything" variant. PID
    /// liveness is the wrong signal for workflow runtimes where the OS
    /// process can die while the logical workflow lives on across
    /// restarts; an unscoped sweep would force-recycle such a workflow's
    /// clone out from under it. Requiring a `scope` makes every caller
    /// name the subtree it knows is dead. Structure your layout so each
    /// workflow/session owns a dedicated directory, then reclaim against
    /// that directory.
    ///
    /// `scope` is matched lexically (see the module's path-normalization
    /// note): a record is in scope when its normalized `dest_path`
    /// starts with the normalized `scope`. Pass an absolute path. To
    /// sweep a whole managed subtree, pass its root; passing the
    /// filesystem root matches every absolute destination (rarely what
    /// you want — that is the unscoped behavior this API exists to
    /// avoid).
    pub fn reclaim_orphans_in(&self, scope: &Path) -> Result<usize, CloneError> {
        reclaim_orphans_in(&self.root, scope)
    }

    /// Remove this repo's recycled slots. Template, anchor, retain repo,
    /// and allocation records are preserved.
    pub fn clean(&self) -> Result<(), CloneError> {
        clean_clones(&self.root).map_err(CloneError::from)
    }

    /// Count of currently-recycled slots (free clones waiting to be
    /// allocated). Cheap directory scan; useful for status display.
    pub fn recycled_slot_count(&self) -> Result<usize, CloneError> {
        let cd = clones_dir(&self.root);
        if !cd.exists() {
            return Ok(0);
        }
        Ok(std::fs::read_dir(&cd)?
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .count())
    }
}

/// A live allocation — the clone materialized at `path()`. Holding this
/// handle does not prevent another process from interacting with the
/// clone; it is a typed wrapper for `path()` plus a recorded path back
/// to the originating repo pool.
///
/// Dropping without [`Self::release`] leaves an allocation record that
/// [`RepoPool::reclaim_orphans_in`] will recover from a future pass.
/// `release` is intentionally not run on drop because it can fail in
/// ways callers should not ignore (lock contention, anchor mismatch).
///
/// Implements `Serialize` + `Deserialize` so consumers can pass the
/// typed handle through durable boundaries (workflow journals, IPC,
/// on-disk state) instead of degrading it to a raw path and
/// reconstructing via [`RepoPool::adopt`] on the other side. The wire
/// format encodes both the clone path and the originating pool's
/// umbrella, so a Deserialize'd handle remains bound to its
/// originating pool.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AllocatedClone {
    path: PathBuf,
    repo_root: PathBuf,
}

impl AllocatedClone {
    /// Path to the materialized clone on disk.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// True iff the clone has tracked-file changes (ignores untracked).
    /// For the stricter "any changes including untracked" check, see
    /// [`Self::is_clean`].
    pub fn has_uncommitted_changes(&self) -> Result<bool, CloneError> {
        has_uncommitted_changes(&self.path).map_err(CloneError::from)
    }

    /// True iff the working tree has no changes at all — neither tracked
    /// modifications nor untracked files. Stricter than
    /// [`Self::has_uncommitted_changes`]; useful for validate-style checks
    /// where any deviation from a pristine state is suspicious.
    pub fn is_clean(&self) -> Result<bool, CloneError> {
        is_clean(&self.path).map_err(CloneError::from)
    }

    /// Discard all uncommitted changes (tracked + untracked) in place.
    /// Clone stays at its current HEAD.
    pub fn discard_changes(&self) -> Result<(), CloneError> {
        discard_changes(&self.path).map_err(CloneError::from)
    }

    /// True iff `commit` is present in the clone's object database.
    /// (Object presence, not graph reachability.)
    pub fn has_commit(&self, commit: impl AsRef<str>) -> Result<bool, CloneError> {
        has_commit(&self.path, commit.as_ref()).map_err(CloneError::from)
    }

    /// Detach HEAD to `commit`, reset, and clean. Useful for moving a
    /// clone to a different SHA after allocate.
    ///
    /// Lightweight and lock-free: it assumes `commit` is already present
    /// in the clone's object database and does no fetching. To move to a
    /// commit the clone may not have yet — recycling the clone for a new
    /// job — use [`Self::reuse_at`].
    pub fn reset_to(&self, commit: impl AsRef<str>) -> Result<(), CloneError> {
        reset_to(&self.path, commit.as_ref()).map_err(CloneError::from)
    }

    /// Re-base this clone onto `commit` in place, fetching it if absent,
    /// so the same handle can be reused for a new job without a
    /// release + re-allocate round-trip.
    ///
    /// Unlike [`Self::reset_to`], this takes the pool lock, fetches
    /// `commit` from the template (then the retain repo) if the clone
    /// doesn't already have it, verifies the pool anchor, and strips any
    /// `refs/retained/**` so the clone starts as clean as a fresh
    /// allocation. It is the in-place equivalent of
    /// `clone.release()?; repo.allocate(path, commit)?` but acquires the
    /// lock once and never renames the directory through a recycled
    /// slot.
    ///
    /// **Destructive.** Discards all uncommitted work and any commits
    /// unreachable from `commit`. Callers needing to preserve WIP must
    /// [`RepoPool::retain_commits`] first, just as they would before
    /// [`Self::release`].
    pub fn reuse_at(&self, commit: impl AsRef<str>) -> Result<(), CloneError> {
        reuse_at(&self.path, &self.repo_root, commit.as_ref()).map_err(CloneError::from)
    }

    /// Current HEAD as a full 40-char SHA.
    pub fn head(&self) -> Result<Sha, CloneError> {
        git_output(&self.path, &["rev-parse", "--verify", "HEAD^{commit}"])
            .map(Sha::new)
            .map_err(CloneError::from)
    }

    /// Resolve any refspec (branch, tag, SHA, `HEAD`, ...) in the clone.
    /// Mirrors [`RepoPool::resolve`] but operates on the clone, useful
    /// after callers create or advance refs within it.
    pub fn resolve(&self, refspec: impl AsRef<str>) -> Result<Sha, CloneError> {
        resolve_commit(&self.path, refspec.as_ref()).map(Sha::new)
    }

    /// Fetch any missing objects from the pool's mirror into the clone,
    /// without releasing or re-allocating. Use when the source repo has
    /// advanced since allocation and the caller needs to pick up new
    /// commits in-flight.
    pub fn fetch_from_template(&self) -> Result<(), CloneError> {
        let template = source_repo(&self.repo_root);
        let template_str = template
            .to_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 template path"))?;
        run_git(&self.path, &["fetch", template_str]).map_err(CloneError::from)
    }

    /// Fetch from an arbitrary remote into the clone. Runs
    /// `git -C <clone> fetch <remote> <refspec>`.
    ///
    /// `remote` is whatever the caller wants to hand to `git fetch` — a
    /// URL, a local path, or a named remote already configured in the
    /// clone. This method does not add, remove, or otherwise mutate the
    /// clone's remote configuration; managing named remotes is the
    /// caller's responsibility (e.g. via `git -C <clone.path()> remote
    /// add ...` before calling, or by passing a URL directly).
    ///
    /// Use this when [`Self::fetch_from_template`] isn't enough — e.g. a
    /// build sandbox that needs to fetch a PR's head ref from a fork's
    /// URL, or a workflow that has pre-configured a named remote and
    /// wants to update a specific refspec from it.
    pub fn fetch(&self, remote: &str, refspec: &str) -> Result<(), CloneError> {
        run_git(&self.path, &["fetch", remote, refspec]).map_err(CloneError::from)
    }

    /// Fetch `commit` from this clone's pool's retain repo into this
    /// clone's object database. See
    /// [`RepoPool::stage_retained_commit`] for the full contract,
    /// return-value semantics, and concurrency notes.
    ///
    /// This method is the ergonomic surface: the handle already
    /// records its originating pool's `repo_root`, so the caller does
    /// not need to thread the [`RepoPool`] through. The pool-side
    /// method is kept for callers that already have a pool reference
    /// and want the symmetry with `retain_commits` / `drop_retained`.
    pub fn stage_retained_commit(&self, commit: &Sha) -> Result<bool, CloneError> {
        try_fetch_retain_only_commit_into(&self.repo_root, &self.path, commit.as_str())
            .map_err(CloneError::from)
    }

    /// Snapshot of the working tree and index, parsed from
    /// `git status --porcelain`.
    ///
    /// Stricter callers can keep using [`Self::is_clean`] /
    /// [`Self::has_uncommitted_changes`] as cheap predicates; `status`
    /// is for callers that want to log or branch on *which* files
    /// changed (e.g. an agent runner reporting why a release failed).
    ///
    /// Bucketing matches what porcelain reports per file. A file can
    /// appear in more than one bucket when both its index column (`X`)
    /// and its worktree column (`Y`) carry status — e.g. `MM` (staged
    /// modification with further unstaged edits) lands in both
    /// `staged` and `modified`. See [`Status`] for the per-bucket
    /// definitions.
    pub fn status(&self) -> Result<Status, CloneError> {
        status(&self.path).map_err(CloneError::from)
    }

    /// Return the clone to the pool's recycled slots. Consumes the
    /// handle. Fails if the clone has tracked-file changes or if the
    /// anchor check rejects it (misrouted clone).
    ///
    /// Holds the pool lock for the entire body — anchor check, dirty
    /// check, `git clean -fd`, and the slot rename. The `clean -fd`
    /// cost scales with the *untracked* footprint of the clone (build
    /// artifacts, generated files), not tracked changes; for pools
    /// backed by repos with large build trees this can be seconds.
    pub fn release(self) -> Result<(), CloneError> {
        release(&self.path, &self.repo_root).map_err(CloneError::from)
    }
}

// ---------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------

/// Force-clean a stranded clone at `record.dest_path` and rename it
/// into a fresh recycled slot under `<repo_dir>/clones/`.
///
/// Handles three states `dest` may be in:
///
/// - **Absent.** The owner crashed before materialization started (or
///   after a clean rename). Nothing to do.
/// - **Half-materialized.** The owner crashed mid-`clone_local` or
///   mid-fetch — `dest` exists but isn't a valid git tree. The
///   sanitization commands fail; we wipe the directory and drop the
///   record so the path is reusable.
/// - **Valid clone.** Sanitize (`reset --hard HEAD` + `clean -fd`)
///   and rename into the next free slot.
fn reclaim_one(repo_dir: &Path, record: &AllocationRecord) -> Result<(), CloneError> {
    let dest = &record.dest_path;
    if !dest.exists() {
        return Ok(());
    }
    // Match `release`'s sanitization. We bypass the
    // `has_uncommitted_changes` check because the clone might be
    // dirty — that's the whole point of reclaim. If either step fails,
    // the dest isn't a valid git tree (probably a crash during
    // `clone_local`); force-remove it and treat the record as purged.
    if run_git(dest, &["reset", "--hard", "HEAD"]).is_err()
        || run_git(dest, &["clean", "-fd"]).is_err()
    {
        std::fs::remove_dir_all(dest)?;
        return Ok(());
    }

    let cd = clones_dir(repo_dir);
    std::fs::create_dir_all(&cd)?;
    let slot = next_slot_index(&cd)?;
    let slot_path = cd.join(slot.to_string());
    std::fs::rename(dest, &slot_path)?;
    Ok(())
}

/// A single acquired-but-not-yet-released clone, owned by one session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OwnershipRecord {
    /// Root of the pool directory the clone was allocated from.
    pub pool_dir: PathBuf,
    /// Name of the repo within the pool.
    pub name: String,
    /// Absolute path to the allocated clone. Must be absolute: this is
    /// what lets `list_ownership`'s self-heal recognize the clone as
    /// gone (and prune the record) once it's released — a relative
    /// path resolved against the wrong working directory would never
    /// be recognized as stale, so it would linger forever instead of
    /// self-healing.
    pub dest: PathBuf,
    /// Commit SHA the clone was checked out to at acquisition time.
    pub commit: String,
    /// Unix timestamp (seconds) when the record was created.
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
        serde_json::from_str(&contents)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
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
pub fn list_ownership(
    state_dir: &Path,
    session_id: &str,
) -> Result<Vec<OwnershipRecord>, CloneError> {
    validate_session_id(session_id)?;
    let path = session_file(state_dir, session_id);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let mut lock = PoolLock::acquire_session(&path)?;
    Ok(read_ownership_pruned(&mut lock)?)
}

/// Test-only entry points.
///
/// Production code must not call into this module. It exists so downstream
/// crates can build [`AllocatedClone`] fixture values in pure unit tests
/// (e.g. for a prompt formatter that reads `path()` without touching the
/// filesystem) without paying the cost of spinning up a real pool. The
/// pool-membership invariant the [`AllocatedClone`] newtype guarantees is
/// intentionally bypassed here; do not depend on the resulting handle for
/// anything that talks to the actual pool layout.
pub mod testing {
    use super::{AllocatedClone, PathBuf};

    /// Construct an [`AllocatedClone`] from raw fields, bypassing the
    /// pool-side validation done by [`super::RepoPool::allocate`] /
    /// [`super::RepoPool::adopt`]. Test-only — production code must use
    /// one of those instead.
    pub fn allocated_clone_for_tests(path: PathBuf, repo_root: PathBuf) -> AllocatedClone {
        AllocatedClone { path, repo_root }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run `body` in a child process of this test binary, alone.
    ///
    /// For a test that must change process-global state (an environment
    /// variable git reads): in the shared test process, other tests running
    /// concurrently would see the change, and it would race any other test
    /// changing the same state. The child runs only `test_path`, marked by
    /// an environment variable so the same test runs `body` there instead
    /// of spawning again. The child must report exactly one passed test, so
    /// a mistyped path cannot pass by running nothing.
    fn run_isolated(test_path: &str, body: impl FnOnce()) {
        const MARK: &str = "CLONE_POOL_ISOLATED_TEST";
        if std::env::var_os(MARK).is_some() {
            body();
            return;
        }
        let out = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_path, "--test-threads=1", "--nocapture"])
            .env(MARK, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && stdout.contains("1 passed"),
            "isolated run of {test_path} failed:\n{stdout}\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    use std::fs;

    fn create_source_repo(dir: &Path) -> PathBuf {
        let source = dir.join("source.git");
        let work = dir.join("source-work");

        Command::new("git")
            .args(["init", "--bare"])
            .arg(&source)
            .output()
            .unwrap();
        Command::new("git")
            .args(["clone"])
            .arg(&source)
            .arg(&work)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(&work)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(&work)
            .output()
            .unwrap();
        fs::write(work.join("README.md"), "# Test\n").unwrap();
        Command::new("git")
            .args(["add", "."])
            .current_dir(&work)
            .output()
            .unwrap();
        Command::new("git")
            .args(["commit", "-m", "initial"])
            .current_dir(&work)
            .output()
            .unwrap();
        Command::new("git")
            .args(["push"])
            .current_dir(&work)
            .output()
            .unwrap();

        source
    }

    /// Set up a per-repo umbrella directory at `parent/<name>` with a
    /// template cloned from `source`. Returns the umbrella path (the
    /// `repo_dir`); the template lives at `<repo_dir>/pool.git/`.
    fn setup_repo(parent: &Path, name: &str, source: &Path) -> PathBuf {
        let rd = parent.join(name);
        std::fs::create_dir_all(&rd).unwrap();
        clone_local(source, &source_repo(&rd)).unwrap();
        rd
    }

    /// Set up a per-repo umbrella directory at `parent/<name>` with a real
    /// mirror built via the production `ensure_pool_mirror` path (the same
    /// one `RepoPool::init` uses), tracking `source`'s default branch.
    /// Unlike `setup_repo`, the mirror this produces has a real `origin`
    /// and `gc.auto=0`. Needed by tests that call `retain_commits` /
    /// `drop_retained_refs` / `record_merged` directly: those functions
    /// require the pool to already be initialized and refuse to fabricate
    /// a mirror themselves.
    fn init_mirror(parent: &Path, name: &str, source: &Path) -> PathBuf {
        let rd = parent.join(name);
        let branch = source_default_branch(source);
        ensure_pool_mirror(&rd, source.to_str().unwrap(), &branch).unwrap();
        rd
    }

    /// Local HEAD lookup that bypasses the `resolve_commit` fetch,
    /// for tests that want the in-memory HEAD of a repo whose origin
    /// may have diverged from it.
    fn head_commit(dir: &Path) -> Sha {
        Sha::new(git_output(dir, &["rev-parse", "--verify", "HEAD^{commit}"]).unwrap())
    }

    #[test]
    fn has_commit_finds_existing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let sha = head_commit(&clone);
        assert!(has_commit(&clone, &sha).unwrap());
    }

    #[test]
    fn has_commit_rejects_missing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        assert!(!has_commit(&clone, "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef").unwrap());
    }

    /// `AllocatedClone::is_clean` distinguishes pristine from
    /// untracked-only-dirty, where `has_uncommitted_changes` does not.
    #[test]
    fn allocated_clone_is_clean_vs_has_uncommitted_changes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let commit = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("alloc");
        let clone = Pool::open(tmp.path())
            .repo("repo")
            .allocate(&dest, &commit)
            .unwrap();

        // Pristine: both predicates agree.
        assert!(clone.is_clean().unwrap(), "fresh clone must be clean");
        assert!(!clone.has_uncommitted_changes().unwrap());

        // Untracked file: is_clean rejects, has_uncommitted_changes still ignores.
        fs::write(clone.path().join("scratch.txt"), "scratch").unwrap();
        assert!(!clone.is_clean().unwrap(), "untracked file must register");
        assert!(
            !clone.has_uncommitted_changes().unwrap(),
            "tracked-only check must still pass with only untracked changes",
        );

        // Tracked modification: both predicates reject.
        fs::write(clone.path().join("README.md"), "modified").unwrap();
        assert!(!clone.is_clean().unwrap());
        assert!(clone.has_uncommitted_changes().unwrap());
    }

    /// `RepoPool::open(repo_dir)` is equivalent to going through
    /// `Pool::open(parent).repo(name)` — both produce a handle whose
    /// methods operate on the same umbrella directory.
    #[test]
    fn repo_pool_open_equivalent_to_pool_repo() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));

        // Via Pool::open(parent).repo(name).
        let via_pool = Pool::open(tmp.path()).repo("repo");
        // Via RepoPool::open(repo_dir).
        let via_direct = RepoPool::open(&rd);

        assert_eq!(via_pool.root(), via_direct.root());
        assert_eq!(via_pool.name(), via_direct.name());

        // Direct constructor: round-trip allocate + release works.
        let dest = tmp.path().join("alloc");
        let clone = via_direct.allocate(&dest, &base).unwrap();
        clone.release().unwrap();
        // Slot 0 must exist in the recycled clones dir.
        assert!(clones_dir(&rd).join("0").exists());
    }

    /// `Pool` and `RepoPool` serialize transparently as their path —
    /// callers can persist them in JSON / TOML config without writing
    /// custom (de)serialization. Round-trip preserves equality.
    #[test]
    fn pool_and_repo_pool_serde_round_trip() {
        let pool = Pool::open("/some/pool");
        let json = serde_json::to_string(&pool).unwrap();
        assert_eq!(
            json, r#""/some/pool""#,
            "Pool must serialize as a path string"
        );
        let back: Pool = serde_json::from_str(&json).unwrap();
        assert_eq!(pool, back);

        let repo = RepoPool::open("/some/pool/myrepo");
        let json = serde_json::to_string(&repo).unwrap();
        assert_eq!(
            json, r#""/some/pool/myrepo""#,
            "RepoPool must serialize as a path string"
        );
        let back: RepoPool = serde_json::from_str(&json).unwrap();
        assert_eq!(repo, back);
    }

    /// `Sha` serializes transparently as the raw string, so consumers
    /// can journal it without writing a custom (de)serializer. Round-
    /// trip preserves equality.
    #[test]
    fn sha_serde_round_trip() {
        let sha = Sha::new("0123456789abcdef0123456789abcdef01234567");
        let json = serde_json::to_string(&sha).unwrap();
        assert_eq!(
            json, r#""0123456789abcdef0123456789abcdef01234567""#,
            "Sha must serialize as a bare string (transparent)"
        );
        let back: Sha = serde_json::from_str(&json).unwrap();
        assert_eq!(sha, back);
    }

    /// `AllocatedClone` serializes round-trip so consumers can persist
    /// the typed handle across durable boundaries (workflow journals,
    /// IPC) instead of degrading to a path + `RepoPool::adopt`. The
    /// Deserialize'd handle is bound to the originating pool and can
    /// `release` cleanly.
    #[test]
    fn allocated_clone_serde_round_trip() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("alloc");
        let clone = Pool::open(tmp.path())
            .repo("repo")
            .allocate(&dest, &base)
            .unwrap();

        let json = serde_json::to_string(&clone).unwrap();
        let back: AllocatedClone = serde_json::from_str(&json).unwrap();
        assert_eq!(clone, back, "AllocatedClone must round-trip via serde");
        assert_eq!(back.path(), dest);

        // The Deserialize'd handle remains bound to its pool and can
        // release — proving repo_root was preserved.
        back.release().unwrap();
        assert!(!dest.exists(), "released clone must vacate dest");
        assert!(
            clones_dir(&rd).join("0").exists(),
            "release via deserialized handle must populate recycled slot"
        );
    }

    /// `AllocatedClone::head` returns the current HEAD SHA, tracks
    /// `reset_to` movements, and matches what `RepoPool::allocate`
    /// asked for at allocation time.
    #[test]
    fn allocated_clone_head_tracks_current_commit() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("alloc");
        let clone = Pool::open(tmp.path())
            .repo("repo")
            .allocate(&dest, &base)
            .unwrap();
        assert_eq!(
            clone.head().unwrap(),
            base,
            "head must equal allocation base"
        );
    }

    /// `AllocatedClone::resolve` works against any refspec the clone
    /// has locally — including HEAD and a full SHA.
    #[test]
    fn allocated_clone_resolve_handles_local_refs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("alloc");
        let clone = Pool::open(tmp.path())
            .repo("repo")
            .allocate(&dest, &base)
            .unwrap();

        assert_eq!(clone.resolve("HEAD").unwrap(), base);
        assert_eq!(clone.resolve(&base).unwrap(), base);
    }

    /// `AllocatedClone::fetch_from_template` brings in new commits that
    /// landed on the template after the clone was allocated, without
    /// needing a release/reallocate cycle.
    #[test]
    fn allocated_clone_fetch_from_template_picks_up_new_commits() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("alloc");
        let clone = Pool::open(tmp.path())
            .repo("repo")
            .allocate(&dest, &base)
            .unwrap();

        // Advance the template's branch by committing directly to it —
        // simpler than the source/fetch roundtrip and exercises the same
        // refspec advertisement that fetch_from_template depends on.
        let tpl = source_repo(&rd);
        run_git(&tpl, &["config", "user.email", "test@test.com"]).unwrap();
        run_git(&tpl, &["config", "user.name", "Test"]).unwrap();
        fs::write(tpl.join("new.txt"), "new").unwrap();
        run_git(&tpl, &["add", "."]).unwrap();
        run_git(&tpl, &["commit", "--no-verify", "-m", "advanced"]).unwrap();
        let new_head = Sha::new(git_output(&tpl, &["rev-parse", "--verify", "HEAD"]).unwrap());
        assert_ne!(new_head, base, "fixture must advance the template HEAD");

        // Before fetch, the clone does not have the new commit.
        assert!(!clone.has_commit(&new_head).unwrap());
        clone.fetch_from_template().unwrap();
        assert!(
            clone.has_commit(&new_head).unwrap(),
            "fetch must pull in new objects"
        );
    }

    /// `reuse_at` moves a live clone to a commit it doesn't yet have by
    /// fetching from the template, in place — the handle stays valid and
    /// the directory is not renamed.
    #[test]
    fn reuse_at_fetches_and_resets_to_new_template_commit() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("alloc");
        let clone = Pool::open(tmp.path())
            .repo("repo")
            .allocate(&dest, &base)
            .unwrap();

        // Advance the template past the allocated base.
        let tpl = source_repo(&rd);
        run_git(&tpl, &["config", "user.email", "test@test.com"]).unwrap();
        run_git(&tpl, &["config", "user.name", "Test"]).unwrap();
        fs::write(tpl.join("new.txt"), "new").unwrap();
        run_git(&tpl, &["add", "."]).unwrap();
        run_git(&tpl, &["commit", "--no-verify", "-m", "advanced"]).unwrap();
        let new_head =
            Sha::new(git_output(&tpl, &["rev-parse", "--verify", "HEAD^{commit}"]).unwrap());
        assert_ne!(new_head, base);
        assert!(
            !clone.has_commit(&new_head).unwrap(),
            "precondition: absent"
        );

        clone.reuse_at(&new_head).unwrap();

        assert_eq!(clone.head().unwrap(), new_head, "reuse_at must move HEAD");
        assert_eq!(clone.path(), dest, "reuse_at must not rename the clone");
        assert!(clone.is_clean().unwrap(), "reuse_at leaves a clean tree");
    }

    /// The template's current branch name, for tests that resolve a tip
    /// worktree against whatever default branch the fixture produced.
    fn template_branch(rd: &Path) -> String {
        git_output(&source_repo(rd), &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap()
    }

    /// A fresh `tip_worktree` checks out the branch tip with real files on
    /// disk, detached at the resolved SHA, sharing the template's objects.
    #[test]
    fn tip_worktree_checks_out_branch_tip() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let branch = template_branch(&rd);
        let tip = head_commit(&source_repo(&rd));

        let path = Pool::open(tmp.path())
            .repo("repo")
            .tip_worktree(&branch)
            .unwrap();

        assert!(path.exists(), "worktree directory must exist");
        assert_eq!(
            fs::read_to_string(path.join("README.md")).unwrap(),
            "# Test\n",
            "the branch-tip file must be checked out",
        );
        assert_eq!(
            head_commit(&path),
            tip,
            "the worktree must be checked out at the branch tip",
        );
    }

    /// A second `tip_worktree` call after origin advances refreshes the
    /// same worktree to the new upstream tip — file content updates in
    /// place.
    #[test]
    fn tip_worktree_refreshes_to_advanced_tip() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let branch = template_branch(&rd);
        let repo = Pool::open(tmp.path()).repo("repo");

        let first = repo.tip_worktree(&branch).unwrap();
        assert!(
            !first.join("advance.txt").exists(),
            "precondition: file absent",
        );

        let new_tip = Sha::new(advance_source(tmp.path()));

        let second = repo.tip_worktree(&branch).unwrap();
        assert_eq!(second, first, "refresh reuses the same worktree path");
        assert_eq!(
            head_commit(&second),
            new_tip,
            "refresh must fast-forward the worktree to origin's new tip",
        );
        assert_eq!(
            fs::read_to_string(second.join("advance.txt")).unwrap(),
            "advance",
            "refresh must materialize the new tip's files",
        );
    }

    /// `tip_worktree` is idempotent on a stationary branch: repeated calls
    /// return the same reusable path without error.
    #[test]
    fn tip_worktree_is_idempotent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let branch = template_branch(&rd);
        let repo = Pool::open(tmp.path()).repo("repo");

        let first = repo.tip_worktree(&branch).unwrap();
        let second = repo.tip_worktree(&branch).unwrap();

        assert_eq!(first, second, "repeated calls return the same path");
        assert!(second.exists());
        assert_eq!(
            fs::read_to_string(second.join("README.md")).unwrap(),
            "# Test\n",
        );
    }

    /// `tip_worktree` materializes the real upstream tip even when the
    /// template's local branch label lags origin. The pool keeps objects
    /// present without advancing `refs/heads/*`, so the template's label is
    /// stale here; resolution against origin must still find the new tip.
    #[test]
    fn tip_worktree_resolves_advanced_origin_past_stale_template_label() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let branch = template_branch(&rd);

        // The template's local label for `branch` at setup time.
        let stale_label = head_commit(&source_repo(&rd));

        // Advance origin by one commit, without any ref-updating fetch into
        // the template — so the template's `refs/heads/<branch>` still
        // points at `stale_label`, reproducing the present-not-current
        // condition the pool maintains.
        let new_tip = Sha::new(advance_source(tmp.path()));
        assert_ne!(
            stale_label, new_tip,
            "precondition: origin must be ahead of the template label",
        );
        assert_eq!(
            head_commit(&source_repo(&rd)),
            stale_label,
            "precondition: template label must still be stale (no fetch happened)",
        );

        let path = Pool::open(tmp.path())
            .repo("repo")
            .tip_worktree(&branch)
            .unwrap();

        assert_eq!(
            head_commit(&path),
            new_tip,
            "tip_worktree must materialize origin's current tip, not the stale local label",
        );
        assert!(
            path.join("advance.txt").exists(),
            "the new tip's file must be checked out",
        );
    }

    /// `reuse_at` moves a clone's HEAD to a WIP commit that lives in the
    /// mirror's retained refs (the post-yield path), mirroring
    /// `allocate`'s retain fast path.
    #[test]
    fn reuse_at_recovers_retained_wip_commit() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));
        let pool = Pool::open(tmp.path()).repo("repo");

        // Stash a WIP commit into the mirror's retained refs, then release it.
        let wip = build_and_retain_artifact(tmp.path(), &pool, &base, "wip");

        // Clone the mirror via a `file://` URL rather than `clone_local`'s
        // bare path. A bare-path clone hits git's local-clone optimization,
        // which hardlinks the *entire* object store — the clone would carry
        // `wip` too even though no ref of its own points at it, and the
        // test could never observe `reuse_at` doing anything (`wip` would
        // already be present before the call). A `file://` URL makes git
        // treat the source like any other remote, transferring only what's
        // reachable from the refs it actually wants — exactly the shape of
        // a clone `reuse_at`'s retain-fetch branch needs to prove itself
        // against.
        let mirror = source_repo(&rd);
        let dest = tmp.path().join("reuse");
        let clone_out = Command::new("git")
            .args(["clone", &format!("file://{}", mirror.display())])
            .arg(&dest)
            .output()
            .unwrap();
        assert!(
            clone_out.status.success(),
            "file:// clone of the mirror failed: {}",
            String::from_utf8_lossy(&clone_out.stderr)
        );
        assert!(
            !has_commit(&dest, &wip).unwrap(),
            "precondition: a file:// clone must not carry the retain-only wip object"
        );

        let clone = testing::allocated_clone_for_tests(dest, rd);
        clone.reuse_at(&wip).unwrap();
        assert_eq!(
            clone.head().unwrap(),
            wip,
            "reuse_at recovers WIP from the mirror's retained refs"
        );
    }

    /// `reuse_at` is destructive: it discards uncommitted work, even when
    /// re-basing onto the same commit the clone already has.
    #[test]
    fn reuse_at_discards_uncommitted_changes() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("alloc");
        let clone = Pool::open(tmp.path())
            .repo("repo")
            .allocate(&dest, &base)
            .unwrap();

        fs::write(dest.join("dirty.txt"), "scratch").unwrap();
        fs::write(dest.join("README.md"), "clobbered").unwrap();
        assert!(!clone.is_clean().unwrap(), "precondition: dirty");

        clone.reuse_at(&base).unwrap();
        assert!(clone.is_clean().unwrap(), "reuse_at must discard changes");
        assert_eq!(clone.head().unwrap(), base);
    }

    /// `reuse_at` keeps the clone continuously allocated — the allocation
    /// record is untouched, so the same handle releases cleanly
    /// afterward (no slot round-trip happened).
    #[test]
    fn reuse_at_preserves_allocation_record() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("alloc");
        let pool = Pool::open(tmp.path()).repo("repo");
        let clone = pool.allocate(&dest, &base).unwrap();

        let alloc_dir = allocated_dir(&rd);
        assert_eq!(count_json_records(&alloc_dir), 1, "allocated");

        clone.reuse_at(&base).unwrap();
        assert_eq!(
            count_json_records(&alloc_dir),
            1,
            "reuse_at must not drop or duplicate the allocation record"
        );
        // The same path is still allocated — no slot was created.
        assert!(!clones_dir(&rd).join("0").exists(), "no slot round-trip");

        // The handle is still valid and releases normally.
        clone.release().unwrap();
        assert_eq!(count_json_records(&alloc_dir), 0, "release clears record");
    }

    /// `AllocatedClone::fetch` happy path: a URL-style remote (a local
    /// path here — same code path as a URL) and an explicit refspec
    /// pull a new commit into the clone without modifying the template.
    #[test]
    fn allocated_clone_fetch_from_arbitrary_remote_succeeds() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));
        let branch = source_default_branch(&source);

        let dest = tmp.path().join("alloc");
        let clone = Pool::open(tmp.path())
            .repo("repo")
            .allocate(&dest, &base)
            .unwrap();

        // Build an external repo that diverges from the template, then
        // fetch its branch into the clone via the clone-pool API.
        let external = tmp.path().join("external");
        Command::new("git")
            .args(["clone"])
            .arg(&source)
            .arg(&external)
            .output()
            .unwrap();
        run_git(&external, &["config", "user.email", "test@test.com"]).unwrap();
        run_git(&external, &["config", "user.name", "Test"]).unwrap();
        fs::write(external.join("external.txt"), "ext").unwrap();
        run_git(&external, &["add", "."]).unwrap();
        run_git(&external, &["commit", "--no-verify", "-m", "ext"]).unwrap();
        let ext_head = Sha::new(git_output(&external, &["rev-parse", "--verify", "HEAD"]).unwrap());
        assert_ne!(ext_head, base, "fixture must produce a divergent commit");

        assert!(
            !clone.has_commit(&ext_head).unwrap(),
            "external commit must be absent before fetch",
        );
        clone.fetch(external.to_str().unwrap(), &branch).unwrap();
        assert!(
            clone.has_commit(&ext_head).unwrap(),
            "fetch must pull the refspec from the URL into the clone",
        );

        // The template is untouched — fetch operates on the clone only,
        // not on shared pool state.
        assert!(
            !has_commit(&source_repo(&rd), &ext_head).unwrap(),
            "template must not learn about the external commit",
        );
    }

    /// `AllocatedClone::fetch` surfaces git's failure when the refspec
    /// does not exist on the remote.
    #[test]
    fn allocated_clone_fetch_errors_on_missing_refspec() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("alloc");
        let clone = Pool::open(tmp.path())
            .repo("repo")
            .allocate(&dest, &base)
            .unwrap();

        let err = clone
            .fetch(
                source_repo(&rd).to_str().unwrap(),
                "refs/heads/does-not-exist",
            )
            .expect_err("missing refspec must error");
        let msg = err.to_string();
        assert!(
            msg.contains("fetch"),
            "error must mention the failed git operation; got: {msg}",
        );
    }

    /// Helper: turn an `AllocatedClone` into a configured worktree so
    /// status-test cases can commit / stage / delete files without
    /// repeating the user.email/user.name boilerplate.
    fn configure_clone_for_commits(clone: &AllocatedClone) {
        run_git(clone.path(), &["config", "user.email", "test@test.com"]).unwrap();
        run_git(clone.path(), &["config", "user.name", "Test"]).unwrap();
    }

    /// `AllocatedClone::status` on a fresh clone reports no changes in
    /// any bucket — equivalent to `is_clean() == true`.
    #[test]
    fn allocated_clone_status_clean() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("alloc");
        let clone = Pool::open(tmp.path())
            .repo("repo")
            .allocate(&dest, &base)
            .unwrap();

        let status = clone.status().unwrap();
        assert_eq!(status, Status::default(), "pristine clone must be empty");
    }

    /// `AllocatedClone::status` reports an unstaged worktree edit
    /// against a tracked file in `modified`, and nowhere else.
    #[test]
    fn allocated_clone_status_modified_only() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("alloc");
        let clone = Pool::open(tmp.path())
            .repo("repo")
            .allocate(&dest, &base)
            .unwrap();
        fs::write(clone.path().join("README.md"), "edited").unwrap();

        let status = clone.status().unwrap();
        assert_eq!(status.modified, vec![PathBuf::from("README.md")]);
        assert!(status.staged.is_empty());
        assert!(status.untracked.is_empty());
        assert!(status.deleted.is_empty());
    }

    /// `AllocatedClone::status` reports an untracked file in
    /// `untracked` and nowhere else.
    #[test]
    fn allocated_clone_status_untracked_only() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("alloc");
        let clone = Pool::open(tmp.path())
            .repo("repo")
            .allocate(&dest, &base)
            .unwrap();
        fs::write(clone.path().join("scratch.txt"), "scratch").unwrap();

        let status = clone.status().unwrap();
        assert_eq!(status.untracked, vec![PathBuf::from("scratch.txt")]);
        assert!(status.modified.is_empty());
        assert!(status.staged.is_empty());
        assert!(status.deleted.is_empty());
    }

    /// `AllocatedClone::status` reports a staged add (`A `) in
    /// `staged`, with nothing in `modified` or `untracked`.
    #[test]
    fn allocated_clone_status_staged_only() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("alloc");
        let clone = Pool::open(tmp.path())
            .repo("repo")
            .allocate(&dest, &base)
            .unwrap();
        configure_clone_for_commits(&clone);
        fs::write(clone.path().join("added.txt"), "added").unwrap();
        run_git(clone.path(), &["add", "added.txt"]).unwrap();

        let status = clone.status().unwrap();
        assert_eq!(status.staged, vec![PathBuf::from("added.txt")]);
        assert!(status.modified.is_empty());
        assert!(status.untracked.is_empty());
        assert!(status.deleted.is_empty());
    }

    /// `AllocatedClone::status` reports an unstaged worktree deletion
    /// (` D`) in `deleted`. The file is not staged so `staged` stays
    /// empty.
    #[test]
    fn allocated_clone_status_deleted_worktree_only() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("alloc");
        let clone = Pool::open(tmp.path())
            .repo("repo")
            .allocate(&dest, &base)
            .unwrap();
        fs::remove_file(clone.path().join("README.md")).unwrap();

        let status = clone.status().unwrap();
        assert_eq!(status.deleted, vec![PathBuf::from("README.md")]);
        assert!(status.staged.is_empty());
        assert!(status.modified.is_empty());
        assert!(status.untracked.is_empty());
    }

    /// `AllocatedClone::status` reports a mixed working tree exactly
    /// once per (file, bucket) pair — including the dual-bucket `MM`
    /// case (staged change with further unstaged edits lands in both
    /// `staged` and `modified`).
    #[test]
    fn allocated_clone_status_mixed() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("alloc");
        let clone = Pool::open(tmp.path())
            .repo("repo")
            .allocate(&dest, &base)
            .unwrap();
        configure_clone_for_commits(&clone);

        // Seed a second tracked file so we can stage + further-edit it
        // (the `MM` case) without conflicting with the other slots.
        fs::write(clone.path().join("dual.txt"), "v1").unwrap();
        run_git(clone.path(), &["add", "dual.txt"]).unwrap();
        run_git(clone.path(), &["commit", "--no-verify", "-m", "seed dual"]).unwrap();

        // Seed to_delete first so it's a real tracked file we can
        // delete from the worktree later.
        fs::write(clone.path().join("to_delete.txt"), "doomed").unwrap();
        run_git(clone.path(), &["add", "to_delete.txt"]).unwrap();
        run_git(
            clone.path(),
            &["commit", "--no-verify", "-m", "seed to_delete"],
        )
        .unwrap();

        // Now build the dirty state (no more commits after this point —
        // any `git add`/`git commit` here would sweep the staged `added.txt`
        // into a commit and stop it from showing up in `status.staged`).
        //
        // Worktree-only edit of a tracked file -> modified.
        fs::write(clone.path().join("README.md"), "worktree edit").unwrap();
        // Untracked file.
        fs::write(clone.path().join("scratch.txt"), "scratch").unwrap();
        // Staged add of a new file (no follow-up commit).
        fs::write(clone.path().join("added.txt"), "added").unwrap();
        run_git(clone.path(), &["add", "added.txt"]).unwrap();
        // Unstaged deletion of a tracked file: remove from worktree
        // without `git rm` (leaves `_D` in porcelain).
        fs::remove_file(clone.path().join("to_delete.txt")).unwrap();
        // `MM`: stage a change to `dual.txt`, then edit again so its
        // worktree differs from the index.
        fs::write(clone.path().join("dual.txt"), "staged").unwrap();
        run_git(clone.path(), &["add", "dual.txt"]).unwrap();
        fs::write(clone.path().join("dual.txt"), "staged + more").unwrap();

        let status = clone.status().unwrap();
        assert!(
            status.modified.contains(&PathBuf::from("README.md")),
            "{status:?}",
        );
        assert!(
            status.modified.contains(&PathBuf::from("dual.txt")),
            "MM file must show in modified: {status:?}",
        );
        assert!(
            status.staged.contains(&PathBuf::from("added.txt")),
            "{status:?}",
        );
        assert!(
            status.staged.contains(&PathBuf::from("dual.txt")),
            "MM file must show in staged: {status:?}",
        );
        assert!(
            status.untracked.contains(&PathBuf::from("scratch.txt")),
            "{status:?}",
        );
        assert!(
            status.deleted.contains(&PathBuf::from("to_delete.txt")),
            "{status:?}",
        );
    }

    /// `parse_status_porcelain` handles the dual-column cases without
    /// requiring a real git invocation: a staged deletion (`D `) lands
    /// in both `staged` and `deleted`; a staged-add-then-worktree-delete
    /// (`AD`) lands in both `staged` and `deleted`; renames record the
    /// destination path.
    #[test]
    fn parse_status_porcelain_dual_column_cases() {
        // Staged deletion: D in index, space in worktree.
        let s = parse_status_porcelain("D  gone.txt\n");
        assert_eq!(s.staged, vec![PathBuf::from("gone.txt")]);
        assert_eq!(s.deleted, vec![PathBuf::from("gone.txt")]);
        assert!(s.modified.is_empty());
        assert!(s.untracked.is_empty());

        // Added to index then deleted in worktree.
        let s = parse_status_porcelain("AD added_then_gone.txt\n");
        assert_eq!(s.staged, vec![PathBuf::from("added_then_gone.txt")]);
        assert_eq!(s.deleted, vec![PathBuf::from("added_then_gone.txt")]);

        // Rename: record the new path only.
        let s = parse_status_porcelain("R  old.txt -> new.txt\n");
        assert_eq!(s.staged, vec![PathBuf::from("new.txt")]);

        // Untracked never co-occurs with other buckets.
        let s = parse_status_porcelain("?? scratch.txt\n");
        assert_eq!(s.untracked, vec![PathBuf::from("scratch.txt")]);
        assert!(s.staged.is_empty());
    }

    // --- Push-retained primitives: preflight + push_retained_to_upstream ---

    /// Helper for push-retained tests: allocate a clone, commit an
    /// artifact on top of `base`, retain it, release. Returns the
    /// artifact's SHA. Mirrors what the implementer-flow would produce.
    fn build_and_retain_artifact(tmp: &Path, pool: &RepoPool, base: &Sha, contents: &str) -> Sha {
        let dest = tmp.join(format!("alloc-{contents}"));
        let clone = pool.allocate(&dest, base).unwrap();
        run_git(clone.path(), &["config", "user.email", "test@test.com"]).unwrap();
        run_git(clone.path(), &["config", "user.name", "Test"]).unwrap();
        fs::write(clone.path().join("artifact.txt"), contents).unwrap();
        run_git(clone.path(), &["add", "."]).unwrap();
        run_git(clone.path(), &["commit", "--no-verify", "-m", "artifact"]).unwrap();
        let sha = Sha::new(
            git_output(clone.path(), &["rev-parse", "--verify", "HEAD^{commit}"]).unwrap(),
        );
        pool.retain_commits(&clone, "test-ns", std::slice::from_ref(&sha))
            .unwrap();
        clone.reset_to(base).unwrap();
        clone.release().unwrap();
        sha
    }

    /// Determine the branch the source repo's HEAD is on (handles repos
    /// initialized with either `main` or `master` as default).
    fn source_default_branch(source: &Path) -> String {
        git_output(source, &["symbolic-ref", "--short", "HEAD"]).unwrap_or_else(|_| "master".into())
    }

    #[test]
    fn preflight_push_retained_reports_fast_forward_over_current_tip() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));
        let pool = Pool::open(tmp.path()).repo("repo");
        let branch = source_default_branch(&source);

        let artifact = build_and_retain_artifact(tmp.path(), &pool, &base, "v1");

        let pf = pool.preflight_push_retained(&artifact, &branch).unwrap();
        assert_eq!(pf.target_at.as_ref(), Some(&base));
        assert_eq!(pf.fast_forward_ok, Some(true));
        assert!(!pf.already_at_tip);
    }

    #[test]
    fn preflight_push_retained_reports_already_at_tip_when_sha_matches() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));
        let pool = Pool::open(tmp.path()).repo("repo");
        let branch = source_default_branch(&source);

        // Retain `base` itself (the current upstream tip).
        let dest = tmp.path().join("alloc-base");
        let clone = pool.allocate(&dest, &base).unwrap();
        pool.retain_commits(&clone, "test-ns", std::slice::from_ref(&base))
            .unwrap();
        clone.release().unwrap();

        let pf = pool.preflight_push_retained(&base, &branch).unwrap();
        assert_eq!(pf.target_at.as_ref(), Some(&base));
        assert!(pf.already_at_tip);
    }

    #[test]
    fn preflight_push_retained_reports_missing_target_branch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));
        let pool = Pool::open(tmp.path()).repo("repo");

        let artifact = build_and_retain_artifact(tmp.path(), &pool, &base, "v1");

        let pf = pool
            .preflight_push_retained(&artifact, "branch-that-does-not-exist")
            .unwrap();
        assert!(pf.target_at.is_none());
        assert!(pf.fast_forward_ok.is_none());
        assert!(!pf.already_at_tip);
    }

    #[test]
    fn push_retained_to_upstream_advances_branch_when_lease_holds() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));
        let pool = Pool::open(tmp.path()).repo("repo");
        let branch = source_default_branch(&source);

        let artifact = build_and_retain_artifact(tmp.path(), &pool, &base, "v1");
        let pf = pool.preflight_push_retained(&artifact, &branch).unwrap();
        let expected = pf.target_at.unwrap();

        let outcome = pool
            .push_retained_to_upstream(&artifact, &branch, &expected)
            .unwrap();
        match outcome {
            PushOutcome::Pushed {
                merged_sha,
                previous_tip,
            } => {
                assert_eq!(merged_sha, artifact);
                assert_eq!(previous_tip, expected);
            }
            other => panic!("expected Pushed, got {other:?}"),
        }

        // Upstream now points to the artifact.
        let upstream_url = source.to_string_lossy().to_string();
        let now_at = ls_remote_branch(&upstream_url, &branch).unwrap();
        assert_eq!(now_at.as_deref(), Some(artifact.as_str()));
    }

    #[test]
    fn push_retained_to_upstream_rejects_stale_lease() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));
        let pool = Pool::open(tmp.path()).repo("repo");
        let branch = source_default_branch(&source);

        // First merger lands an artifact upstream successfully.
        let artifact1 = build_and_retain_artifact(tmp.path(), &pool, &base, "v1");
        let pf1 = pool.preflight_push_retained(&artifact1, &branch).unwrap();
        let expected1 = pf1.target_at.unwrap();
        let outcome1 = pool
            .push_retained_to_upstream(&artifact1, &branch, &expected1)
            .unwrap();
        assert!(matches!(outcome1, PushOutcome::Pushed { .. }));

        // Second merger preflights against the OLD tip, then tries to
        // push — the lease check must reject (upstream is now at
        // artifact1, not base).
        //
        // To exercise this we build a second artifact descending from
        // artifact1 (so it would be a valid fast-forward against the
        // *current* tip), but pass `base` as `expected_target_at` to
        // simulate a stale preflight.
        let work = tmp.path().join("source-work");
        // Bring artifact1 into source-work so we can branch from it.
        run_git(&work, &["fetch", "origin"]).unwrap();
        run_git(&work, &["reset", "--hard", artifact1.as_str()]).unwrap();
        fs::write(work.join("v2.txt"), "v2").unwrap();
        run_git(&work, &["add", "."]).unwrap();
        run_git(&work, &["commit", "--no-verify", "-m", "v2 from source"]).unwrap();
        let artifact2 =
            Sha::new(git_output(&work, &["rev-parse", "--verify", "HEAD^{commit}"]).unwrap());
        // Push artifact2 into the retain repo so the pool has it.
        let retain_repo = source_repo(&rd);
        let retain_str = retain_repo.to_str().unwrap();
        run_git(
            &work,
            &[
                "push",
                "--no-verify",
                retain_str,
                &format!(
                    "{}:{}",
                    artifact2.as_str(),
                    refname::wip_ref("test-ns", artifact2.as_str()).unwrap()
                ),
            ],
        )
        .unwrap();

        let outcome2 = pool
            .push_retained_to_upstream(&artifact2, &branch, &base)
            .unwrap();
        match outcome2 {
            PushOutcome::LeaseStale {
                current_tip,
                expected,
            } => {
                assert_eq!(current_tip, artifact1);
                assert_eq!(expected, base);
            }
            other => panic!("expected LeaseStale, got {other:?}"),
        }
    }

    #[test]
    fn push_retained_to_upstream_short_circuits_already_at_tip() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));
        let pool = Pool::open(tmp.path()).repo("repo");
        let branch = source_default_branch(&source);

        // Retain `base` itself, then "push" it — upstream's tip already
        // equals base, no push attempted.
        let dest = tmp.path().join("alloc-base");
        let clone = pool.allocate(&dest, &base).unwrap();
        pool.retain_commits(&clone, "test-ns", std::slice::from_ref(&base))
            .unwrap();
        clone.release().unwrap();

        let outcome = pool
            .push_retained_to_upstream(&base, &branch, &base)
            .unwrap();
        match outcome {
            PushOutcome::AlreadyAtTip { tip } => assert_eq!(tip, base),
            other => panic!("expected AlreadyAtTip, got {other:?}"),
        }
    }

    // ---
    // ensure_upstream_branch / upstream_tip (lazy topic-branch creation).
    // ---

    #[test]
    fn ensure_upstream_branch_creates_missing_branch_at_base_tip() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));
        let pool = Pool::open(tmp.path()).repo("repo");
        let default = source_default_branch(&source);
        let upstream_url = source.to_string_lossy().to_string();

        let outcome = pool.ensure_upstream_branch("topic/x", &default).unwrap();
        match outcome {
            EnsureBranchOutcome::Created { branch, at } => {
                assert_eq!(branch, "topic/x");
                assert_eq!(at, base);
            }
            other => panic!("expected Created, got {other:?}"),
        }
        // The branch now exists upstream, rooted at the default-branch tip.
        let at = ls_remote_branch(&upstream_url, "topic/x").unwrap();
        assert_eq!(at.as_deref(), Some(base.as_str()));
    }

    #[test]
    fn ensure_upstream_branch_is_idempotent_when_branch_exists() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));
        let pool = Pool::open(tmp.path()).repo("repo");
        let default = source_default_branch(&source);

        // First call creates it.
        assert!(matches!(
            pool.ensure_upstream_branch("topic/x", &default).unwrap(),
            EnsureBranchOutcome::Created { .. }
        ));
        // Second call is a no-op reporting the existing tip.
        match pool.ensure_upstream_branch("topic/x", &default).unwrap() {
            EnsureBranchOutcome::AlreadyExists { branch, at } => {
                assert_eq!(branch, "topic/x");
                assert_eq!(at, base);
            }
            other => panic!("expected AlreadyExists, got {other:?}"),
        }
    }

    #[test]
    fn ensure_upstream_branch_errors_when_base_ref_missing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let _rd = setup_repo(tmp.path(), "repo", &source);
        let pool = Pool::open(tmp.path()).repo("repo");

        let err = pool
            .ensure_upstream_branch("topic/x", "no-such-base-branch")
            .unwrap_err();
        assert!(
            err.to_string().contains("no-such-base-branch"),
            "error should name the missing base ref: {err}"
        );
    }

    #[test]
    fn upstream_tip_reports_tip_and_none_for_missing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));
        let pool = Pool::open(tmp.path()).repo("repo");
        let default = source_default_branch(&source);

        assert_eq!(pool.upstream_tip(&default).unwrap(), Some(base));
        assert_eq!(pool.upstream_tip("nope-not-here").unwrap(), None);
    }

    // ---
    // push_retained_branch_to_remote (PR-head-style ref creation on an
    // arbitrary remote, no FF lease, target ref may not pre-exist).
    // ---

    /// Helper for the remote-push tests: create an empty bare repo at
    /// `path` (no initial commit, no refs) and return the URL string
    /// suitable to hand to git as a remote.
    fn make_empty_bare(path: &Path) -> String {
        Command::new("git")
            .args(["init", "--bare"])
            .arg(path)
            .output()
            .unwrap();
        path.to_string_lossy().to_string()
    }

    /// Helper: `git show-ref <ref>` on a bare repo, returns the SHA or
    /// `None` if the ref doesn't exist.
    fn show_ref(bare: &Path, refname: &str) -> Option<String> {
        let out = Command::new("git")
            .args(["show-ref", "--verify", refname])
            .current_dir(bare)
            .output()
            .unwrap();
        if !out.status.success() {
            return None;
        }
        // Output: "<sha> <refname>"
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .next()
            .map(|s| s.to_string())
    }

    #[test]
    fn push_retained_branch_to_remote_creates_fresh_ref() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let _rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&_rd));
        let pool = Pool::open(tmp.path()).repo("repo");

        // Retain an artifact in the pool so the retain repo has the
        // SHA we'll push.
        let artifact = build_and_retain_artifact(tmp.path(), &pool, &base, "v1");

        // Spin up a fresh bare remote with no refs at all — the target
        // branch most definitely does not exist there, which is the
        // whole motivating use case (PR head ref creation).
        let remote = tmp.path().join("pr-head.git");
        let remote_url = make_empty_bare(&remote);

        let outcome = pool
            .push_retained_branch_to_remote(&artifact, &remote_url, "pr-42-head")
            .unwrap();
        match outcome {
            RemotePushOutcome::Pushed { sha } => assert_eq!(sha, artifact),
            other => panic!("expected Pushed, got {other:?}"),
        }

        // Round-trip: verify the SHA actually landed on the remote.
        let landed = show_ref(&remote, "refs/heads/pr-42-head");
        assert_eq!(landed.as_deref(), Some(artifact.as_str()));
    }

    #[test]
    fn push_retained_branch_to_remote_idempotent_when_ref_already_at_sha() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let _rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&_rd));
        let pool = Pool::open(tmp.path()).repo("repo");

        let artifact = build_and_retain_artifact(tmp.path(), &pool, &base, "v1");
        let remote = tmp.path().join("pr-head.git");
        let remote_url = make_empty_bare(&remote);

        // First push: creates the ref.
        let first = pool
            .push_retained_branch_to_remote(&artifact, &remote_url, "pr-42-head")
            .unwrap();
        assert!(matches!(first, RemotePushOutcome::Pushed { .. }));

        // Second push of the same SHA: remote already at target →
        // AlreadyAtTarget, no transfer. Models a retry of a prior
        // successful push whose connection dropped.
        let second = pool
            .push_retained_branch_to_remote(&artifact, &remote_url, "pr-42-head")
            .unwrap();
        match second {
            RemotePushOutcome::AlreadyAtTarget { sha } => assert_eq!(sha, artifact),
            other => panic!("expected AlreadyAtTarget, got {other:?}"),
        }

        // Ref is still where we left it.
        let landed = show_ref(&remote, "refs/heads/pr-42-head");
        assert_eq!(landed.as_deref(), Some(artifact.as_str()));
    }

    #[test]
    fn push_retained_branch_to_remote_rejects_when_ref_exists_at_different_sha() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let _rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&_rd));
        let pool = Pool::open(tmp.path()).repo("repo");

        // Two artifacts, both retained — neither is an ancestor of the
        // other (both descend from `base`, diverging at the first
        // commit), so pushing one over the other is a non-FF.
        let artifact1 = build_and_retain_artifact(tmp.path(), &pool, &base, "v1");
        let artifact2 = build_and_retain_artifact(tmp.path(), &pool, &base, "v2");
        assert_ne!(
            artifact1, artifact2,
            "test setup must produce distinct shas"
        );

        let remote = tmp.path().join("pr-head.git");
        let remote_url = make_empty_bare(&remote);

        // First caller wins the race: lands artifact1 at the target ref.
        let first = pool
            .push_retained_branch_to_remote(&artifact1, &remote_url, "pr-42-head")
            .unwrap();
        assert!(matches!(first, RemotePushOutcome::Pushed { .. }));

        // Second caller tries to publish a different SHA at the same
        // ref — server rejects as non-FF, we return RefAlreadyExists
        // with the current_sha so the caller can recognize the lost
        // race.
        let second = pool
            .push_retained_branch_to_remote(&artifact2, &remote_url, "pr-42-head")
            .unwrap();
        match second {
            RemotePushOutcome::RefAlreadyExists { current_sha } => {
                assert_eq!(current_sha, artifact1);
            }
            other => panic!("expected RefAlreadyExists, got {other:?}"),
        }

        // Ref unchanged on the remote — the rejected push must not
        // have any side effect.
        let landed = show_ref(&remote, "refs/heads/pr-42-head");
        assert_eq!(landed.as_deref(), Some(artifact1.as_str()));
    }

    #[test]
    fn push_retained_branch_to_remote_errors_when_sha_not_retained() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let _rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&_rd));
        let pool = Pool::open(tmp.path()).repo("repo");

        // Initialize the retain repo by retaining something we don't
        // intend to push.
        let _ = build_and_retain_artifact(tmp.path(), &pool, &base, "real");

        let remote = tmp.path().join("pr-head.git");
        let remote_url = make_empty_bare(&remote);

        // A SHA that isn't in the retain repo: precondition fails
        // before any network I/O.
        let fake = Sha::new("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string());
        let err = pool
            .push_retained_branch_to_remote(&fake, &remote_url, "pr-42-head")
            .unwrap_err();
        match err {
            CloneError::Other(io_err) => {
                assert_eq!(io_err.kind(), io::ErrorKind::NotFound);
            }
            other => panic!("expected CloneError::Other(NotFound), got {other:?}"),
        }
        // Remote untouched.
        assert!(show_ref(&remote, "refs/heads/pr-42-head").is_none());
    }

    #[test]
    fn push_retained_branch_to_remote_rejects_when_retain_repo_missing() {
        // No retain repo created at all (no init, no allocate, no
        // retain). The precondition guard must trigger.
        let tmp = tempfile::TempDir::new().unwrap();
        let pool = Pool::open(tmp.path()).repo("repo");

        let remote = tmp.path().join("pr-head.git");
        let remote_url = make_empty_bare(&remote);

        let fake = Sha::new("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string());
        let err = pool
            .push_retained_branch_to_remote(&fake, &remote_url, "pr-42-head")
            .unwrap_err();
        match err {
            CloneError::Other(io_err) => {
                assert_eq!(io_err.kind(), io::ErrorKind::NotFound);
            }
            other => panic!("expected CloneError::Other(NotFound), got {other:?}"),
        }
    }

    #[test]
    fn force_push_retained_branch_to_remote_creates_fresh_ref() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let _rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&_rd));
        let pool = Pool::open(tmp.path()).repo("repo");

        let artifact = build_and_retain_artifact(tmp.path(), &pool, &base, "v1");

        let remote = tmp.path().join("job-head.git");
        let remote_url = make_empty_bare(&remote);

        // No ref yet: force-push creates it, same as the non-force path.
        let outcome = pool
            .force_push_retained_branch_to_remote(&artifact, &remote_url, "job-7-head")
            .unwrap();
        match outcome {
            RemotePushOutcome::Pushed { sha } => assert_eq!(sha, artifact),
            other => panic!("expected Pushed, got {other:?}"),
        }

        let landed = show_ref(&remote, "refs/heads/job-7-head");
        assert_eq!(landed.as_deref(), Some(artifact.as_str()));
    }

    #[test]
    fn force_push_retained_branch_to_remote_idempotent_when_ref_already_at_sha() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let _rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&_rd));
        let pool = Pool::open(tmp.path()).repo("repo");

        let artifact = build_and_retain_artifact(tmp.path(), &pool, &base, "v1");
        let remote = tmp.path().join("job-head.git");
        let remote_url = make_empty_bare(&remote);

        let first = pool
            .force_push_retained_branch_to_remote(&artifact, &remote_url, "job-7-head")
            .unwrap();
        assert!(matches!(first, RemotePushOutcome::Pushed { .. }));

        // Re-push of the same SHA: remote already at target →
        // AlreadyAtTarget, no transfer.
        let second = pool
            .force_push_retained_branch_to_remote(&artifact, &remote_url, "job-7-head")
            .unwrap();
        match second {
            RemotePushOutcome::AlreadyAtTarget { sha } => assert_eq!(sha, artifact),
            other => panic!("expected AlreadyAtTarget, got {other:?}"),
        }

        let landed = show_ref(&remote, "refs/heads/job-7-head");
        assert_eq!(landed.as_deref(), Some(artifact.as_str()));
    }

    #[test]
    fn force_push_retained_branch_to_remote_advances_ref_at_different_sha() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let _rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&_rd));
        let pool = Pool::open(tmp.path()).repo("repo");

        // Two retained artifacts that diverge from `base` — neither is
        // an ancestor of the other, so moving the ref between them is a
        // non-fast-forward. The non-force method returns
        // `RefAlreadyExists` for this exact setup; the force method
        // must instead advance the branch.
        let artifact1 = build_and_retain_artifact(tmp.path(), &pool, &base, "v1");
        let artifact2 = build_and_retain_artifact(tmp.path(), &pool, &base, "v2");
        assert_ne!(
            artifact1, artifact2,
            "test setup must produce distinct shas"
        );

        let remote = tmp.path().join("job-head.git");
        let remote_url = make_empty_bare(&remote);

        // First iteration lands artifact1.
        let first = pool
            .force_push_retained_branch_to_remote(&artifact1, &remote_url, "job-7-head")
            .unwrap();
        assert!(matches!(first, RemotePushOutcome::Pushed { .. }));

        // Next iteration: the single writer re-publishes a new head.
        // The branch already exists at a different SHA, but force
        // advances it rather than rejecting as `RefAlreadyExists`.
        let second = pool
            .force_push_retained_branch_to_remote(&artifact2, &remote_url, "job-7-head")
            .unwrap();
        match second {
            RemotePushOutcome::Pushed { sha } => assert_eq!(sha, artifact2),
            other => panic!("expected Pushed, got {other:?}"),
        }

        // The remote branch now points at the new head.
        let landed = show_ref(&remote, "refs/heads/job-7-head");
        assert_eq!(landed.as_deref(), Some(artifact2.as_str()));
    }

    #[test]
    fn force_push_retained_branch_to_remote_errors_when_sha_not_retained() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let _rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&_rd));
        let pool = Pool::open(tmp.path()).repo("repo");

        // Initialize the retain repo by retaining something we don't
        // intend to push.
        let _ = build_and_retain_artifact(tmp.path(), &pool, &base, "real");

        let remote = tmp.path().join("job-head.git");
        let remote_url = make_empty_bare(&remote);

        // A SHA that isn't in the retain repo: precondition fails
        // before any network I/O.
        let fake = Sha::new("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string());
        let err = pool
            .force_push_retained_branch_to_remote(&fake, &remote_url, "job-7-head")
            .unwrap_err();
        match err {
            CloneError::Other(io_err) => {
                assert_eq!(io_err.kind(), io::ErrorKind::NotFound);
            }
            other => panic!("expected CloneError::Other(NotFound), got {other:?}"),
        }
        assert!(show_ref(&remote, "refs/heads/job-7-head").is_none());
    }

    #[test]
    fn force_push_retained_branch_to_remote_rejects_when_retain_repo_missing() {
        // No retain repo created at all (no init, no allocate, no
        // retain). The precondition guard must trigger.
        let tmp = tempfile::TempDir::new().unwrap();
        let pool = Pool::open(tmp.path()).repo("repo");

        let remote = tmp.path().join("job-head.git");
        let remote_url = make_empty_bare(&remote);

        let fake = Sha::new("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string());
        let err = pool
            .force_push_retained_branch_to_remote(&fake, &remote_url, "job-7-head")
            .unwrap_err();
        match err {
            CloneError::Other(io_err) => {
                assert_eq!(io_err.kind(), io::ErrorKind::NotFound);
            }
            other => panic!("expected CloneError::Other(NotFound), got {other:?}"),
        }
    }

    /// `classify_push_porcelain_success` distinguishes the three
    /// success flag characters that matter for
    /// `push_retained_branch_to_remote`:
    /// `*` (new ref), `=` (up to date), ` `/`+`/`-` (updated).
    #[test]
    fn classify_push_porcelain_success_distinguishes_flags() {
        // New ref → NewRef.
        let stdout = "To /tmp/remote.git\n\
                      *\trefs/heads/pr-42:refs/heads/pr-42\t[new branch]\nDone\n";
        assert_eq!(
            classify_push_porcelain_success(stdout),
            Some(PushSuccessClass::NewRef),
        );

        // Up-to-date → UpToDate.
        let stdout = "To /tmp/remote.git\n\
                      =\trefs/heads/pr-42:refs/heads/pr-42\t[up to date]\n";
        assert_eq!(
            classify_push_porcelain_success(stdout),
            Some(PushSuccessClass::UpToDate),
        );

        // Fast-forward update → Updated.
        let stdout = " \trefs/heads/pr-42:refs/heads/pr-42\t<sha1>..<sha2>\n";
        assert_eq!(
            classify_push_porcelain_success(stdout),
            Some(PushSuccessClass::Updated),
        );

        // Forced update → also Updated (we don't distinguish + from
        // space; both mean the ref moved).
        let stdout = "+\trefs/heads/pr-42:refs/heads/pr-42\t<sha1>...<sha2>\n";
        assert_eq!(
            classify_push_porcelain_success(stdout),
            Some(PushSuccessClass::Updated),
        );

        // No per-ref status line → None.
        assert_eq!(
            classify_push_porcelain_success("To /tmp/remote.git\nDone\n"),
            None,
        );
        assert_eq!(classify_push_porcelain_success(""), None);
    }

    /// `classify_push_porcelain` maps every per-ref rejection reason
    /// the production callsite cares about into the corresponding
    /// `PushFailureClass`. Crafted porcelain inputs exercise paths
    /// that are impractical to provoke deterministically through a
    /// real `git push` (lease-race timing windows, server-side
    /// `denyNonFastForwards`, etc.) — the classifier is pure, so
    /// inputs synthesized here are equivalent to git's emitted output.
    #[test]
    fn classify_push_porcelain_maps_known_reasons() {
        // Stale-info → LeaseStale. Header lines and trailers must be
        // ignored so the classifier handles the full real output, not
        // just the one rejection line.
        let stdout = "To /tmp/upstream\n\
                      !\trefs/heads/main:refs/heads/main\t[rejected] (stale info)\n\
                      Done\n";
        assert_eq!(
            classify_push_porcelain(stdout),
            PushFailureClass::LeaseStale,
        );

        // Non-fast-forward → NotFastForward.
        let stdout = "To /tmp/upstream\n\
                      !\trefs/heads/main:refs/heads/main\t[rejected] (non-fast-forward)\n";
        assert_eq!(
            classify_push_porcelain(stdout),
            PushFailureClass::NotFastForward,
        );

        // `fetch first` is the server-side equivalent; same class.
        let stdout = "!\trefs/heads/main:refs/heads/main\t[rejected] (fetch first)\n";
        assert_eq!(
            classify_push_porcelain(stdout),
            PushFailureClass::NotFastForward,
        );

        // Unknown rejection reason → OtherRejection, carrying the
        // code for operator diagnostics.
        let stdout =
            "!\trefs/heads/main:refs/heads/main\t[remote rejected] (pre-receive hook declined)\n";
        assert_eq!(
            classify_push_porcelain(stdout),
            PushFailureClass::OtherRejection {
                reason: Some("pre-receive hook declined".to_string()),
            },
        );

        // Rejection with no reason still classifies as a rejection
        // (with `reason: None`) so the outer code can format a
        // diagnostic without losing the fact that a rejection
        // happened.
        let stdout = "!\trefs/heads/main:refs/heads/main\t[rejected]\n";
        assert_eq!(
            classify_push_porcelain(stdout),
            PushFailureClass::OtherRejection { reason: None },
        );

        // No per-ref status line at all → NoRejection. Real example:
        // git failed early (transport, auth, DNS) before any ref was
        // attempted, so stdout is empty / header-only.
        assert_eq!(
            classify_push_porcelain("To /tmp/upstream\nDone\n"),
            PushFailureClass::NoRejection,
        );
        assert_eq!(classify_push_porcelain(""), PushFailureClass::NoRejection);
    }

    /// `parse_push_porcelain_line` distinguishes the documented flag
    /// characters and extracts the trailing `(reason)`.
    #[test]
    fn parse_push_porcelain_line_classifies_known_flags() {
        // Rejected with a reason — the case `push_retained_to_upstream`
        // classification depends on.
        let rejected = parse_push_porcelain_line(
            "!\trefs/heads/main:refs/heads/main\t[rejected] (stale info)",
        );
        assert_eq!(
            rejected,
            Some(PushPorcelainStatus::Rejected {
                reason: Some("stale info".to_string()),
            }),
        );

        let non_ff = parse_push_porcelain_line(
            "!\trefs/heads/main:refs/heads/main\t[rejected] (non-fast-forward)",
        );
        assert_eq!(
            non_ff,
            Some(PushPorcelainStatus::Rejected {
                reason: Some("non-fast-forward".to_string()),
            }),
        );

        // Rejected with no reason — caller falls through to
        // `OtherGitError` rather than misclassifying.
        let rejected_no_reason =
            parse_push_porcelain_line("!\trefs/heads/main:refs/heads/main\t[rejected]");
        assert_eq!(
            rejected_no_reason,
            Some(PushPorcelainStatus::Rejected { reason: None }),
        );

        // Success flags — `Updated`. We don't need to distinguish ` `
        // vs `+` vs `*` vs `-` since the outer call already short-
        // circuits via `out.status.success()`.
        assert_eq!(
            parse_push_porcelain_line(" \trefs/heads/x:refs/heads/x\t<sha1>..<sha2>"),
            Some(PushPorcelainStatus::Updated),
        );
        assert_eq!(
            parse_push_porcelain_line("+\trefs/heads/x:refs/heads/x\t<sha1>...<sha2>"),
            Some(PushPorcelainStatus::Updated),
        );
        assert_eq!(
            parse_push_porcelain_line("*\trefs/heads/new:refs/heads/new\t[new branch]"),
            Some(PushPorcelainStatus::Updated),
        );
        assert_eq!(
            parse_push_porcelain_line("-\t:refs/heads/gone\t[deleted]"),
            Some(PushPorcelainStatus::Updated),
        );

        // Up-to-date — distinct because it implies no transfer.
        assert_eq!(
            parse_push_porcelain_line("=\trefs/heads/x:refs/heads/x\t[up to date]"),
            Some(PushPorcelainStatus::UpToDate),
        );

        // Non-ref lines must parse as `None` so callers can
        // `lines().filter_map(parse_push_porcelain_line)`.
        assert!(parse_push_porcelain_line("To git@example.com:foo/bar.git").is_none());
        assert!(parse_push_porcelain_line("Done").is_none());
        assert!(parse_push_porcelain_line("").is_none());
        // Unknown leading char — defensive `None`.
        assert!(parse_push_porcelain_line("X\tfoo").is_none());
    }

    /// `RepoPool::adopt` lets you reconstruct an `AllocatedClone` from a
    /// path that came from an earlier `allocate` — round-trip
    /// allocate → drop → adopt → release must work, and the allocation
    /// record must be cleaned up. This is the CLI's primary release
    /// path (`clone-pool release <path> <pool> <name>`).
    #[test]
    fn adopt_round_trip_releases_and_clears_record() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("alloc");
        let pool = Pool::open(tmp.path());

        // Allocate, then drop the handle without releasing.
        {
            let _clone = pool.repo("repo").allocate(&dest, &base).unwrap();
        }
        // The allocation record should exist on disk.
        let alloc_dir = allocated_dir(&rd);
        assert_eq!(
            count_json_records(&alloc_dir),
            1,
            "allocate must leave a record"
        );

        // Reconstruct via adopt and release — must succeed and clear the record.
        pool.repo("repo").adopt(&dest).unwrap().release().unwrap();
        assert_eq!(
            count_json_records(&alloc_dir),
            0,
            "release via adopt must drop the allocation record (path-identity)"
        );
        // The clone must have been moved into a recycled slot.
        assert!(!dest.exists(), "released clone must be renamed out of dest");
        assert!(clones_dir(&rd).join("0").exists(), "slot 0 should exist");
    }

    /// `adopt` rejects a path that was never allocated from this pool.
    /// Without this check, a typo'd or stale path would silently
    /// produce a handle whose `release` would no-op (no record to
    /// clear) and could move arbitrary directories into recycled slots.
    #[test]
    fn adopt_rejects_paths_with_no_allocation_record() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let _rd = setup_repo(tmp.path(), "repo", &source);

        // A real git repo, but never allocated from this pool.
        let stray = tmp.path().join("stray");
        clone_local(&source, &stray).unwrap();

        let err = Pool::open(tmp.path())
            .repo("repo")
            .adopt(&stray)
            .expect_err("adopt must reject paths with no allocation record");
        assert!(
            matches!(&err, CloneError::Other(e) if e.kind() == io::ErrorKind::NotFound),
            "expected NotFound, got: {err:?}"
        );
        let msg = err.to_string();
        assert!(
            msg.contains("no allocation record"),
            "error must explain missing record; got: {msg}"
        );
    }

    /// `adopt` rejects a path that does not exist on disk.
    #[test]
    fn adopt_rejects_nonexistent_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let _rd = setup_repo(tmp.path(), "repo", &source);

        let err = Pool::open(tmp.path())
            .repo("repo")
            .adopt(tmp.path().join("nope"))
            .expect_err("adopt must reject nonexistent paths");
        assert!(
            matches!(&err, CloneError::Other(e) if e.kind() == io::ErrorKind::NotFound),
            "expected NotFound, got: {err:?}"
        );
        assert!(err.to_string().contains("does not exist"));
    }

    /// `adopt` rejects a directory that is not a git repo (no `.git`
    /// entry). Guards against silent corruption when a recycled slot
    /// was wiped or the path was reused for unrelated content.
    #[test]
    fn adopt_rejects_non_git_directory() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let _rd = setup_repo(tmp.path(), "repo", &source);

        let bare_dir = tmp.path().join("not-a-repo");
        std::fs::create_dir(&bare_dir).unwrap();

        let err = Pool::open(tmp.path())
            .repo("repo")
            .adopt(&bare_dir)
            .expect_err("adopt must reject non-git directories");
        assert!(
            matches!(&err, CloneError::Other(e) if e.kind() == io::ErrorKind::NotFound),
            "expected NotFound, got: {err:?}"
        );
        assert!(err.to_string().contains(".git"));
    }

    /// Helper for adopt_round_trip_releases_and_clears_record.
    fn count_json_records(alloc_dir: &Path) -> usize {
        if !alloc_dir.exists() {
            return 0;
        }
        std::fs::read_dir(alloc_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .map(|n| n.ends_with(".json") && !n.starts_with('.'))
                    .unwrap_or(false)
            })
            .count()
    }

    #[test]
    fn retain_commits_copies_objects_into_retain_repo() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let sha = head_commit(&clone);
        let rd = init_mirror(tmp.path(), "pool", &source);

        retain_commits(&clone, &rd, "test-ns", std::slice::from_ref(&sha)).unwrap();

        let retain_repo = source_repo(&rd);
        assert!(retain_repo.exists(), "mirror should exist");
        assert!(
            has_commit(&retain_repo, &sha).unwrap(),
            "retain repo should contain the SHA after retain_commits"
        );
    }

    /// `ref_exists_for` (the primitive behind
    /// `RepoPool::retain_reachable_in_namespace`) answers "held *by this
    /// namespace*", not "present anywhere": a sha retained under `proj` is
    /// found under `proj`'s encoded prefix but not under a sibling
    /// namespace, the trailing-slash prefix does not leak across the
    /// `proj`/`proj2` boundary, and an object absent from the repo is `false`.
    #[test]
    fn ref_exists_for_is_namespace_scoped() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = init_mirror(tmp.path(), "pool", &source);

        // Two distinct in-flight commits, retained under two namespaces.
        let clone_a = tmp.path().join("clone-a");
        clone_local(&source, &clone_a).unwrap();
        run_git(&clone_a, &["config", "user.email", "t@t.com"]).unwrap();
        run_git(&clone_a, &["config", "user.name", "T"]).unwrap();
        fs::write(clone_a.join("a"), "a").unwrap();
        run_git(&clone_a, &["add", "."]).unwrap();
        run_git(&clone_a, &["commit", "-m", "a"]).unwrap();
        let sha_a = head_commit(&clone_a);

        let clone_b = tmp.path().join("clone-b");
        clone_local(&source, &clone_b).unwrap();
        run_git(&clone_b, &["config", "user.email", "t@t.com"]).unwrap();
        run_git(&clone_b, &["config", "user.name", "T"]).unwrap();
        fs::write(clone_b.join("b"), "b").unwrap();
        run_git(&clone_b, &["add", "."]).unwrap();
        run_git(&clone_b, &["commit", "-m", "b"]).unwrap();
        let sha_b = head_commit(&clone_b);

        retain_commits(&clone_a, &rd, "proj", std::slice::from_ref(&sha_a)).unwrap();
        retain_commits(&clone_b, &rd, "proj2", std::slice::from_ref(&sha_b)).unwrap();

        let retain = source_repo(&rd);
        let proj = refname::wip_prefix("proj").unwrap();
        let proj2 = refname::wip_prefix("proj2").unwrap();
        let other = refname::wip_prefix("other").unwrap();

        // Held by its own namespace.
        assert!(ref_exists_for(&retain, sha_a.as_str(), &proj).unwrap());
        // Present in the repo, but not under a sibling namespace.
        assert!(!ref_exists_for(&retain, sha_a.as_str(), &other).unwrap());
        // The trailing-slash prefix must not let `proj/` match a `proj2/` ref:
        // sha_b lives only under proj2 and must read as unheld by proj.
        assert!(ref_exists_for(&retain, sha_b.as_str(), &proj2).unwrap());
        assert!(!ref_exists_for(&retain, sha_b.as_str(), &proj).unwrap());
        // An object entirely absent from the repo is `false`, not an error.
        let absent = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
        assert!(!ref_exists_for(&retain, absent, &proj).unwrap());
    }

    /// `ref_exists_at` (the primitive behind the merged-ledger half of
    /// `RepoPool::reachable` and the whole of
    /// `RepoPool::retain_reachable_in_namespace`) is a direct lookup on one
    /// known ref name, not a listing over a namespace: present, absent, and
    /// probe-failure are each a distinct, independently-testable outcome —
    /// the same three-way split `ref_exists_for` makes, pinned here for the
    /// exact-lookup mechanism specifically since it is a different git
    /// command (`rev-parse --verify --quiet`, not `for-each-ref`).
    #[test]
    fn ref_exists_at_distinguishes_present_absent_and_probe_failure() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let sha = head_commit(&clone);
        let rd = init_mirror(tmp.path(), "pool", &source);
        // Copies the object into the retain repo without writing a merged-
        // ledger ref, so the ledger ref below starts genuinely absent.
        retain_commits(&clone, &rd, "test-ns", std::slice::from_ref(&sha)).unwrap();

        let retain = source_repo(&rd);
        let merged = refname::merged_ref(sha.as_str());

        // Absent: the object is present in the repo, but no ledger ref
        // names it yet. A clean `false`, not an error.
        assert!(
            !ref_exists_at(&retain, &merged).unwrap(),
            "no ledger ref yet -> false"
        );

        // Present: write the ledger ref directly (the write phase of
        // `record_merged`, without its fetch-if-absent phase — the object
        // is already here).
        reftxn::set_ref(&retain, &merged, sha.as_str()).unwrap();
        assert!(
            ref_exists_at(&retain, &merged).unwrap(),
            "ledger ref written -> true"
        );

        // Probe failure: `rev-parse` cannot even run in this repo, and that
        // must not collapse to either verdict.
        fs::write(retain.join("config"), "[core\nbroken").unwrap();
        assert!(
            ref_exists_at(&retain, &merged).is_err(),
            "a broken repo config must surface as an error, not a verdict"
        );
    }

    /// `retain_commits` must mean "ensure THIS namespace anchors the sha", not
    /// "make sure the object exists somewhere". An object already present under
    /// another owner's namespace must still get the caller's own anchor —
    /// otherwise the other owner's drop reclaims a commit this caller was told
    /// it had retained.
    #[test]
    fn retain_commits_anchors_own_namespace_for_already_present_sha() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        run_git(&clone, &["config", "user.email", "t@t.com"]).unwrap();
        run_git(&clone, &["config", "user.name", "T"]).unwrap();
        fs::write(clone.join("f"), "c").unwrap();
        run_git(&clone, &["add", "."]).unwrap();
        run_git(&clone, &["commit", "-m", "c"]).unwrap();
        let sha = head_commit(&clone);
        let rd = init_mirror(tmp.path(), "pool", &source);

        // Owner A retains it; the object is now present in the retain repo.
        retain_commits(&clone, &rd, "proj-a", std::slice::from_ref(&sha)).unwrap();
        // Owner B retains the same sha: the object is present, but B must still
        // get its own anchor.
        retain_commits(&clone, &rd, "proj-b", std::slice::from_ref(&sha)).unwrap();

        let retain = source_repo(&rd);
        let proj_b = refname::wip_prefix("proj-b").unwrap();
        assert!(
            ref_exists_for(&retain, sha.as_str(), &proj_b).unwrap(),
            "the second owner must hold its own anchor for an already-present sha"
        );

        // A's teardown must not reclaim B's commit.
        drop_retained_refs(&rd, "proj-a").unwrap();
        assert!(
            ref_exists_for(&retain, sha.as_str(), &proj_b).unwrap(),
            "dropping the first owner's namespace must leave the second owner's anchor"
        );
    }

    #[test]
    fn retain_commits_is_idempotent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let sha = head_commit(&clone);
        let rd = init_mirror(tmp.path(), "pool", &source);

        retain_commits(&clone, &rd, "test-ns", std::slice::from_ref(&sha)).unwrap();
        // Second call must not error and must leave the SHA reachable.
        retain_commits(&clone, &rd, "test-ns", std::slice::from_ref(&sha)).unwrap();

        let retain_repo = source_repo(&rd);
        assert!(has_commit(&retain_repo, &sha).unwrap());
    }

    /// Concurrent `retain_commits` against one pool must not corrupt the
    /// mirror. This is the case the retain lock exists for: without it,
    /// racing fetches and ref writes into the same bare repo could
    /// interleave and leave a malformed layout. With the lock, every SHA
    /// lands and is retained. `git fsck` proves the object db / refs are
    /// intact.
    #[test]
    fn retain_commits_is_safe_under_concurrency() {
        use std::sync::Arc;
        use std::thread;

        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = init_mirror(tmp.path(), "pool", &source);

        // Pre-build N clones, each with a distinct extra commit, so the
        // threads push different objects and different refs.
        let n = 8;
        let mut work = Vec::new();
        for i in 0..n {
            let clone = tmp.path().join(format!("clone-{i}"));
            clone_local(&source, &clone).unwrap();
            run_git(&clone, &["config", "user.email", "t@t.com"]).unwrap();
            run_git(&clone, &["config", "user.name", "T"]).unwrap();
            fs::write(clone.join(format!("f{i}")), format!("c{i}")).unwrap();
            run_git(&clone, &["add", "."]).unwrap();
            run_git(&clone, &["commit", "-m", &format!("c{i}")]).unwrap();
            let sha = head_commit(&clone);
            work.push((clone, sha));
        }

        // Race retain_commits from N threads against the same pool.
        let rd = Arc::new(rd);
        let handles: Vec<_> = work
            .clone()
            .into_iter()
            .map(|(clone, sha)| {
                let rd = Arc::clone(&rd);
                thread::spawn(move || {
                    retain_commits(&clone, &rd, "ns", std::slice::from_ref(&sha)).unwrap();
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }

        let retain_repo = source_repo(&rd);
        assert!(
            retain_repo.exists(),
            "retain repo must be created exactly once"
        );
        let fsck = Command::new("git")
            .args(["fsck", "--full"])
            .current_dir(&retain_repo)
            .output()
            .unwrap();
        assert!(
            fsck.status.success(),
            "retain repo corrupted under concurrency: {}",
            String::from_utf8_lossy(&fsck.stderr)
        );
        for (_clone, sha) in &work {
            assert!(
                has_commit(&retain_repo, sha).unwrap(),
                "every concurrently-retained SHA must be present: {sha}"
            );
        }
    }

    #[test]
    fn retain_commits_skips_missing_shas_gracefully() {
        // A stale retain list referencing a SHA the clone no longer has
        // should not fail the call — the release path must not error on
        // best-effort retain.
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let real_sha = head_commit(&clone);
        let rd = init_mirror(tmp.path(), "pool", &source);
        let stale = Sha::new("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef");

        retain_commits(&clone, &rd, "test-ns", &[real_sha.clone(), stale.clone()]).unwrap();

        let retain_repo = source_repo(&rd);
        assert!(has_commit(&retain_repo, &real_sha).unwrap());
        assert!(!has_commit(&retain_repo, &stale).unwrap());
    }

    #[test]
    fn retain_commits_empty_list_is_noop() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let rd = tmp.path().join("pool");
        fs::create_dir_all(&rd).unwrap();

        retain_commits(&clone, &rd, "test-ns", &[]).unwrap();

        // Empty list shouldn't even create the retain repo (no need yet).
        assert!(!source_repo(&rd).exists());
    }

    /// `retain_commits` must refuse to fabricate a mirror. A lazily
    /// `git init --bare`'d stand-in would lack the `origin` remote and
    /// `gc.auto=0` that `RepoPool::init`/`build_mirror` set up, and would
    /// then permanently wedge the pool: a later `init` would see the
    /// mirror already present (`is_initialized() == true`) and skip
    /// straight to `ensure_branch`, which fails forever against a repo
    /// with no `origin`.
    #[test]
    fn retain_commits_errors_when_pool_not_initialized() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let sha = head_commit(&clone);
        let rd = tmp.path().join("pool");
        fs::create_dir_all(&rd).unwrap();

        let err = retain_commits(&clone, &rd, "test-ns", std::slice::from_ref(&sha))
            .expect_err("retain_commits must refuse an uninitialized pool");
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        // No half-formed mirror was left behind.
        assert!(!source_repo(&rd).exists());
    }

    /// `record_merged` has the same postcondition as `retain_commits`
    /// (see `retain_commits_errors_when_pool_not_initialized`): no
    /// fabricated mirror, ever.
    #[test]
    fn record_merged_errors_when_pool_not_initialized() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rd = tmp.path().join("pool");
        fs::create_dir_all(&rd).unwrap();
        let sha = Sha::new("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef");

        let err = record_merged(&rd, sha.as_str())
            .expect_err("record_merged must refuse an uninitialized pool");
        match err {
            CloneError::Other(e) => assert_eq!(e.kind(), io::ErrorKind::NotFound),
            other => panic!("expected CloneError::Other(NotFound), got {other:?}"),
        }
        assert!(!source_repo(&rd).exists());
    }

    /// A probe failure on `has_commit(clone_dir, sha)` from inside
    /// `retain_commits` must surface as an `Err`, not be silently
    /// collapsed into "SHA absent". Otherwise the retention contract
    /// is broken: the SHA is dropped from the retain set and may be
    /// GC'd before the next call.
    ///
    /// We exercise the path by pointing `clone_dir` at a path that
    /// exists but is NOT a git repository. `git cat-file -e <sha>`
    /// against a non-repo exits 128 (not 1), which `has_commit`
    /// distinguishes from "absent" and returns as an `io::Error`.
    /// The error must propagate up through `retain_commits`.
    #[test]
    fn retain_commits_propagates_has_commit_io_error_on_clone_dir() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());

        // `clone_dir` exists but is deliberately NOT a git repository, so
        // `has_commit` will fail with a non-1 exit (typically 128, "not a
        // git repository").
        let not_a_repo = tmp.path().join("not-a-repo");
        fs::create_dir_all(&not_a_repo).unwrap();

        let rd = init_mirror(tmp.path(), "pool", &source);

        // Sanity-check: confirm the underlying probe really does return
        // Err for this path, so the test is exercising the intended code
        // path rather than e.g. an exit-1 "absent" case.
        let probe = has_commit(&not_a_repo, "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef");
        assert!(
            probe.is_err(),
            "test precondition: has_commit against a non-repo should Err, got {:?}",
            probe
        );

        let sha = Sha::new("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef");
        let result = retain_commits(&not_a_repo, &rd, "test-ns", std::slice::from_ref(&sha));

        assert!(
            result.is_err(),
            "retain_commits must propagate has_commit IO error, got Ok"
        );
    }

    /// Companion to the above: a genuine "SHA absent from a valid repo"
    /// must STILL be silently skipped — the best-effort behavior for
    /// stale retain lists (also exercised by
    /// `retain_commits_skips_missing_shas_gracefully`) must remain
    /// intact. This guards against accidentally turning an exit-1
    /// absence into an Err.
    #[test]
    fn retain_commits_still_skips_genuinely_absent_sha() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let rd = init_mirror(tmp.path(), "pool", &source);
        let stale = Sha::new("deadbeefdeadbeefdeadbeefdeadbeefdeadbeef");

        retain_commits(&clone, &rd, "test-ns", std::slice::from_ref(&stale))
            .expect("genuine SHA absence must remain a silent skip, not an Err");

        // The stale SHA should not have been imported into the retain repo.
        let retain_repo = source_repo(&rd);
        if retain_repo.exists() {
            assert!(!has_commit(&retain_repo, &stale).unwrap());
        }
    }

    /// Verify that `allocate` finds a retained SHA among the pool's
    /// retained refs and fetches it into the destination slot, rather
    /// than failing with "fatal: reference is not a tree" when the SHA
    /// is absent from the template.
    #[test]
    fn allocate_uses_retained_refs_for_wip_sha() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let template = source_repo(&rd);
        let base_commit = head_commit(&template);

        // Create a clone, make a WIP commit on it that is NOT in the template.
        let wip_clone = tmp.path().join("wip-clone");
        clone_local(&template, &wip_clone).unwrap();
        // Configure git user for the commit
        Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(&wip_clone)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(&wip_clone)
            .output()
            .unwrap();
        fs::write(wip_clone.join("wip.txt"), "work in progress").unwrap();
        run_git(&wip_clone, &["add", "."]).unwrap();
        run_git(&wip_clone, &["commit", "--no-verify", "-m", "WIP commit"]).unwrap();
        let wip_sha = head_commit(&wip_clone);

        // The WIP SHA is NOT in the template.
        assert!(
            !has_commit(&template, &wip_sha).unwrap(),
            "WIP SHA should not be in the template yet"
        );

        // Retain the WIP SHA into the pool's bare retain repo.
        retain_commits(&wip_clone, &rd, "pr-1", std::slice::from_ref(&wip_sha)).unwrap();

        // Reset the WIP clone to base (no longer has WIP SHA reachable from HEAD).
        run_git(&wip_clone, &["checkout", "--detach", base_commit.as_str()]).unwrap();
        run_git(&wip_clone, &["reset", "--hard", base_commit.as_str()]).unwrap();
        // Release the clone back to the pool (no pool slots for the base commit).
        release(&wip_clone, &rd).unwrap();

        // Now allocate a fresh dest slot requesting the WIP SHA as base_commit.
        // This should succeed via the retain repo path, not fail with "reference
        // is not a tree".
        let dest = tmp.path().join("dest");
        allocate(&rd, &dest, &wip_sha).unwrap();

        assert!(dest.exists(), "dest should exist after allocate");
        assert_eq!(
            head_commit(&dest),
            wip_sha,
            "dest HEAD should be at the retained WIP SHA"
        );
        assert!(
            has_commit(&dest, &wip_sha).unwrap(),
            "dest should contain the WIP SHA"
        );
    }

    /// C6 regression: after `allocate` materializes via the retain-repo
    /// path, the destination clone must contain the requested SHA's
    /// objects but must NOT carry any `refs/retained/**` refs. The old
    /// wildcard refspec (`+refs/retained/*:refs/retained/*`) pulled
    /// every retained namespace into the clone, which then leaked into
    /// the recycled slot on release. SHA-direct fetch lands objects
    /// under FETCH_HEAD only.
    #[test]
    fn allocate_via_retain_does_not_pull_refs_retained_into_clone() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let template = source_repo(&rd);
        let base_commit = head_commit(&template);

        // Build a WIP clone and create two distinct WIP commits, retained
        // under separate namespaces. The allocate call below requests
        // only the first one; the second's refs/retained ref must not
        // appear in the destination clone.
        let wip_clone = tmp.path().join("wip-clone");
        clone_local(&template, &wip_clone).unwrap();
        Command::new("git")
            .args(["config", "user.email", "test@test.com"])
            .current_dir(&wip_clone)
            .output()
            .unwrap();
        Command::new("git")
            .args(["config", "user.name", "Test"])
            .current_dir(&wip_clone)
            .output()
            .unwrap();

        fs::write(wip_clone.join("a.txt"), "a").unwrap();
        run_git(&wip_clone, &["add", "."]).unwrap();
        run_git(&wip_clone, &["commit", "--no-verify", "-m", "wip a"]).unwrap();
        let wip_a = head_commit(&wip_clone);
        retain_commits(&wip_clone, &rd, "pr-a", std::slice::from_ref(&wip_a)).unwrap();

        run_git(&wip_clone, &["reset", "--hard", base_commit.as_str()]).unwrap();
        fs::write(wip_clone.join("b.txt"), "b").unwrap();
        run_git(&wip_clone, &["add", "."]).unwrap();
        run_git(&wip_clone, &["commit", "--no-verify", "-m", "wip b"]).unwrap();
        let wip_b = head_commit(&wip_clone);
        retain_commits(&wip_clone, &rd, "pr-b", std::slice::from_ref(&wip_b)).unwrap();

        // Allocate a destination requesting only `wip_a`. No recycled
        // slot exists, so `materialize_allocation` takes the retain-repo
        // path: clone_local from template, then SHA-direct fetch, then
        // reset_to.
        let dest = tmp.path().join("dest");
        allocate(&rd, &dest, &wip_a).unwrap();

        assert_eq!(
            head_commit(&dest),
            wip_a,
            "dest HEAD should be at the requested WIP SHA"
        );
        assert!(
            has_commit(&dest, &wip_a).unwrap(),
            "dest must contain the requested SHA"
        );

        // The destination must NOT carry any refs/retained/** refs.
        let retained = git_output(
            &dest,
            &["for-each-ref", "--format=%(refname)", "refs/retained"],
        )
        .unwrap();
        assert!(
            retained.is_empty(),
            "dest should have no refs/retained/** refs, got: {retained:?}"
        );

        // Specifically: the other namespace's ref must not have leaked
        // in even though both refs live in the retain repo.
        let other_ref = refname::wip_ref("pr-b", wip_b.as_str()).unwrap();
        let check = Command::new("git")
            .args(["rev-parse", "--verify", &other_ref])
            .current_dir(&dest)
            .output()
            .unwrap();
        assert!(
            !check.status.success(),
            "other namespace's retained ref must not appear in dest"
        );
    }

    /// C6 regression: even if a clone somehow carries `refs/retained/**`
    /// refs at release time, `release` must strip them before the slot
    /// rename so the recycled slot never serves stale retained refs to
    /// the next allocator. Simulates the leak by writing a retained ref
    /// directly into the clone (mirrors what the pre-C6 wildcard fetch
    /// would have left behind).
    #[test]
    fn release_strips_retained_refs_before_recycling_slot() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let template = source_repo(&rd);
        let base_commit = head_commit(&template);

        // First allocate writes the pool anchor; we need a clone to release.
        let dest = tmp.path().join("dest");
        allocate(&rd, &dest, &base_commit).unwrap();

        // Plant a refs/retained/** ref pointing at HEAD, simulating what
        // a wildcard-fetch (pre-C6) or any future code path that writes
        // retained refs into a clone would have left.
        let stale_ref = "refs/retained/leftover/abc";
        run_git(&dest, &["update-ref", stale_ref, base_commit.as_str()]).unwrap();
        let before = git_output(
            &dest,
            &["for-each-ref", "--format=%(refname)", "refs/retained"],
        )
        .unwrap();
        assert!(
            before.lines().any(|l| l.trim() == stale_ref),
            "precondition: planted ref should be visible, got: {before:?}"
        );

        release(&dest, &rd).unwrap();

        // Find the recycled slot directory (next_slot_index starts at 0).
        let cd = clones_dir(&rd);
        let slot = cd.join("0");
        assert!(
            slot.exists(),
            "recycled slot dir should exist at {}",
            slot.display()
        );

        let after = git_output(
            &slot,
            &["for-each-ref", "--format=%(refname)", "refs/retained"],
        )
        .unwrap();
        assert!(
            after.is_empty(),
            "recycled slot must have no refs/retained/** refs, got: {after:?}"
        );
    }

    /// Verify that `drop_retained_refs` removes all refs under a
    /// namespace's encoded prefix and leaves other namespaces intact.
    #[test]
    fn drop_retained_refs_removes_namespace_refs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let sha = head_commit(&clone);
        let rd = init_mirror(tmp.path(), "pool", &source);

        // Retain SHA under two different namespaces.
        retain_commits(&clone, &rd, "pr-1", std::slice::from_ref(&sha)).unwrap();
        retain_commits(&clone, &rd, "pr-2", std::slice::from_ref(&sha)).unwrap();

        let retain_repo = source_repo(&rd);

        // Both namespaces should be present initially.
        assert!(has_commit(&retain_repo, &sha).unwrap());

        // Drop only the pr-1 namespace.
        drop_retained_refs(&rd, "pr-1").unwrap();

        // The SHA is still reachable via pr-2's ref.
        assert!(
            has_commit(&retain_repo, &sha).unwrap(),
            "SHA should still be reachable via pr-2's ref"
        );

        // pr-1's ref is gone.
        let ref_name = refname::wip_ref("pr-1", sha.as_str()).unwrap();
        let check = Command::new("git")
            .args(["rev-parse", "--verify", &ref_name])
            .current_dir(&retain_repo)
            .output()
            .unwrap();
        assert!(
            !check.status.success(),
            "pr-1's retained ref should be deleted"
        );

        // Now drop pr-2 as well.
        drop_retained_refs(&rd, "pr-2").unwrap();

        // SHA is no longer anchored; the retain repo may still have objects
        // but the ref is gone.
        let ref_name2 = refname::wip_ref("pr-2", sha.as_str()).unwrap();
        let check2 = Command::new("git")
            .args(["rev-parse", "--verify", &ref_name2])
            .current_dir(&retain_repo)
            .output()
            .unwrap();
        assert!(
            !check2.status.success(),
            "pr-2's retained ref should be deleted"
        );
    }

    /// Verify that `drop_retained_refs` is a no-op when the namespace has no
    /// refs, and also a no-op when the mirror doesn't exist at all.
    #[test]
    fn drop_retained_refs_is_noop_when_empty() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rd = tmp.path().join("pool");
        fs::create_dir_all(&rd).unwrap();

        // No mirror at all — should be a no-op.
        drop_retained_refs(&rd, "pr-99").unwrap();

        // Initialize the mirror and retain something, but nothing under pr-99.
        let source = create_source_repo(tmp.path());
        ensure_pool_mirror(
            &rd,
            source.to_str().unwrap(),
            &source_default_branch(&source),
        )
        .unwrap();
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let sha = head_commit(&clone);
        retain_commits(&clone, &rd, "pr-1", &[sha]).unwrap();

        // Dropping a different namespace is a no-op.
        drop_retained_refs(&rd, "pr-99").unwrap();
    }

    #[test]
    fn reset_to_checks_out_commit() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let sha = head_commit(&clone);

        fs::write(clone.join("README.md"), "modified").unwrap();
        fs::write(clone.join("new.txt"), "new file").unwrap();

        reset_to(&clone, &sha).unwrap();
        assert!(is_clean(&clone).unwrap());
        assert!(!clone.join("new.txt").exists());
        assert_eq!(head_commit(&clone), sha);
    }

    #[test]
    fn release_succeeds_when_clean() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();

        let rd = tmp.path().join("repo");
        release(&clone, &rd).unwrap();

        assert!(!clone.exists());
        assert!(clones_dir(&rd).join("0").exists());
    }

    #[test]
    fn release_fails_when_dirty() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();

        fs::write(clone.join("dirty.txt"), "dirty").unwrap();
        Command::new("git")
            .args(["add", "dirty.txt"])
            .current_dir(&clone)
            .output()
            .unwrap();

        let rd = tmp.path().join("repo");
        let err = release(&clone, &rd).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(clone.exists());
    }

    #[test]
    fn release_succeeds_with_untracked_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();

        // Untracked file — release should still succeed (clean -fd handles it)
        fs::write(clone.join("build_artifact.o"), "binary junk").unwrap();

        let rd = tmp.path().join("repo");
        release(&clone, &rd).unwrap();

        assert!(!clone.exists());
        // Verify the untracked file was cleaned
        let slot = clones_dir(&rd).join("0");
        assert!(!slot.join("build_artifact.o").exists());
    }

    #[test]
    fn allocate_uses_recycled_slot() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let template = source_repo(&rd);
        let commit = head_commit(&template);

        let first = tmp.path().join("first");
        clone_local(&template, &first).unwrap();
        release(&first, &rd).unwrap();

        let dest = tmp.path().join("reused");
        allocate(&rd, &dest, &commit).unwrap();

        assert!(dest.exists());
        assert_eq!(head_commit(&dest), commit);
        assert!(take_free_slot(&clones_dir(&rd), "deadbeef")
            .unwrap()
            .is_none());
    }

    #[test]
    fn allocate_fetches_missing_commit_into_recycled() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let template = source_repo(&rd);
        let old_commit = head_commit(&template);

        // Release a clone at old_commit
        let first = tmp.path().join("first");
        clone_local(&template, &first).unwrap();
        release(&first, &rd).unwrap();

        // Add a new commit directly in the template (bypass hooks in test)
        fs::write(template.join("new.txt"), "new").unwrap();
        run_git(&template, &["add", "."]).unwrap();
        run_git(&template, &["commit", "--no-verify", "-m", "second"]).unwrap();
        let new_commit = head_commit(&template);
        assert_ne!(old_commit, new_commit);

        // Allocate with new commit — should fetch into recycled clone
        let dest = tmp.path().join("reused");
        allocate(&rd, &dest, &new_commit).unwrap();

        assert!(dest.exists());
        assert_eq!(head_commit(&dest), new_commit);
    }

    #[test]
    fn allocate_falls_back_to_fresh() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let commit = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("fresh");
        allocate(&rd, &dest, &commit).unwrap();

        assert!(dest.exists());
        assert_eq!(head_commit(&dest), commit);
    }

    #[test]
    fn allocate_preserves_slot_when_prepare_clone_fails() {
        // Regression: when `prepare_clone` fails on a slot that was just
        // renamed out of `clones/` (e.g. transient fetch failure or an
        // unresolvable commit), the slot must be restored to `clones/`
        // rather than wiped — otherwise every transient hiccup
        // permanently shrinks the pool by one slot.
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let cd = clones_dir(&rd);

        // Pre-populate one recycled slot by releasing a known-good clone.
        let first = tmp.path().join("first");
        clone_local(&source_repo(&rd), &first).unwrap();
        release(&first, &rd).unwrap();
        let slots_before = std::fs::read_dir(&cd).unwrap().count();
        assert_eq!(slots_before, 1, "expected exactly one slot after release");

        // Allocate with a bogus SHA. `take_free_slot` returns the only
        // slot as a fallback; the rename succeeds but `prepare_clone`
        // fails inside `reset_to` because the commit can't be resolved
        // anywhere (template or slot).
        let dest = tmp.path().join("doomed");
        let bogus = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
        let err = allocate(&rd, &dest, bogus).expect_err("allocate should fail on bogus SHA");
        assert!(
            err.to_string().contains(bogus) || err.to_string().contains("deadbeef"),
            "error should mention the missing commit, got: {err}"
        );

        // The slot must be back in `clones/`, restored under the same
        // pool lock. Half-prepared `dest` must not leak.
        assert!(!dest.exists(), "doomed dest should not leak after failure");
        let slots_after = std::fs::read_dir(&cd).unwrap().count();
        assert_eq!(
            slots_after, slots_before,
            "slot count must be preserved across prepare_clone failure"
        );

        // The restored slot is still a usable clone: a re-allocate at
        // the (valid) template HEAD picks it up cleanly.
        let commit = head_commit(&source_repo(&rd));
        let dest2 = tmp.path().join("recovered");
        allocate(&rd, &dest2, &commit).unwrap();
        assert!(dest2.exists());
        assert_eq!(head_commit(&dest2), commit);
        // And the recycled pool is now drained (slot was consumed by
        // the successful second allocate), confirming the restored slot
        // was a first-class member of `clones/`.
        let slots_final = std::fs::read_dir(&cd).unwrap().count();
        assert_eq!(slots_final, 0);
    }

    #[test]
    fn full_cycle_allocate_release_reallocate() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let commit = head_commit(&source_repo(&rd));

        let s1 = tmp.path().join("session1");
        allocate(&rd, &s1, &commit).unwrap();
        assert_eq!(head_commit(&s1), commit);

        release(&s1, &rd).unwrap();
        assert!(!s1.exists());

        let s2 = tmp.path().join("session2");
        allocate(&rd, &s2, &commit).unwrap();
        assert_eq!(head_commit(&s2), commit);
        assert!(take_free_slot(&clones_dir(&rd), "deadbeef")
            .unwrap()
            .is_none());
    }

    // --- Concurrency tests ---

    #[test]
    fn concurrent_releases_produce_distinct_slots() {
        use std::sync::Arc;
        use std::thread;

        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = Arc::new(setup_repo(tmp.path(), "repo", &source));
        let template = source_repo(&rd);

        // Pre-create N clones that the threads will release in parallel.
        let n: u32 = 8;
        let mut clones = Vec::new();
        for i in 0..n {
            let clone = tmp.path().join(format!("c{i}"));
            clone_local(&template, &clone).unwrap();
            clones.push(clone);
        }

        let mut handles = Vec::new();
        for clone in clones {
            let rd = Arc::clone(&rd);
            handles.push(thread::spawn(move || release(&clone, &rd)));
        }
        for h in handles {
            h.join().unwrap().unwrap();
        }

        // Every release must have produced a distinct numeric slot.
        let cd = clones_dir(&rd);
        let mut slot_nums: Vec<u32> = std::fs::read_dir(&cd)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().to_str().and_then(|s| s.parse::<u32>().ok()))
            .collect();
        slot_nums.sort();
        assert_eq!(slot_nums, (0..n).collect::<Vec<_>>());
    }

    #[test]
    fn concurrent_allocates_get_distinct_clones() {
        use std::sync::Arc;
        use std::thread;

        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = Arc::new(setup_repo(tmp.path(), "repo", &source));
        let commit = Arc::new(head_commit(&source_repo(&rd)));
        let template = source_repo(&rd);
        let dest_root = Arc::new(tmp.path().join("dests"));
        std::fs::create_dir_all(&*dest_root).unwrap();

        // Pre-fill the pool so the allocators race on the shared slots.
        let n: u32 = 6;
        for i in 0..n {
            let clone = tmp.path().join(format!("seed{i}"));
            clone_local(&template, &clone).unwrap();
            release(&clone, &rd).unwrap();
        }

        let mut handles = Vec::new();
        for i in 0..n {
            let rd = Arc::clone(&rd);
            let commit = Arc::clone(&commit);
            let dest_root = Arc::clone(&dest_root);
            handles.push(thread::spawn(move || {
                let dest = dest_root.join(format!("d{i}"));
                allocate(&rd, &dest, commit.as_str()).map(|_| dest)
            }));
        }

        let mut dests = Vec::new();
        for h in handles {
            dests.push(h.join().unwrap().unwrap());
        }

        // Every allocation succeeded with a distinct destination, and all
        // slots are now empty.
        let unique: std::collections::HashSet<_> = dests.iter().cloned().collect();
        assert_eq!(unique.len(), n as usize);
        for d in &dests {
            assert_eq!(head_commit(d), *commit);
        }
        assert!(take_free_slot(&clones_dir(&rd), "deadbeef")
            .unwrap()
            .is_none());
    }

    // --- resolve_commit fetch behavior ---

    /// Set up a source repo plus a clone of it, return both paths.
    /// The clone has `origin` pointing at the source.
    fn source_and_clone(tmp: &Path) -> (PathBuf, PathBuf) {
        let source = create_source_repo(tmp);
        let clone = tmp.join("template");
        clone_local(&source, &clone).unwrap();
        (source, clone)
    }

    /// Advance the source's default branch by one commit and return
    /// the new SHA. Done via the `source-work` checkout
    /// `create_source_repo` left behind.
    fn advance_source(tmp: &Path) -> String {
        let work = tmp.join("source-work");
        fs::write(work.join("advance.txt"), "advance").unwrap();
        run_git(&work, &["add", "."]).unwrap();
        run_git(&work, &["commit", "--no-verify", "-m", "advance"]).unwrap();
        run_git(&work, &["push"]).unwrap();
        git_output(&work, &["rev-parse", "HEAD"]).unwrap()
    }

    /// `resolve_commit` returns the locally-known SHA for a branch that
    /// exists in the clone, even after the upstream has advanced: it answers
    /// from local state only. Upstream's current tip is `ensure_branch`'s
    /// question, answered from origin.
    #[test]
    fn resolve_commit_returns_local_sha_when_branch_exists_locally() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (_source, clone) = source_and_clone(tmp.path());

        // Determine the default branch of the clone.
        let branch = git_output(&clone, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();
        let local_sha = git_output(&clone, &["rev-parse", &branch]).unwrap();

        // Advance origin so the clone's local view is now behind upstream.
        let new_sha = advance_source(tmp.path());
        assert_ne!(local_sha, new_sha);

        // resolve_commit resolves from local state — returns the locally-known
        // SHA, not the upstream's tip.
        let resolved = resolve_commit(&clone, &branch).unwrap();
        assert_eq!(resolved, local_sha, "expected local SHA, not upstream tip");
    }

    #[test]
    fn resolve_commit_resolves_sha_without_fetch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (_source, clone) = source_and_clone(tmp.path());

        let branch = git_output(&clone, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();
        let original_sha = git_output(&clone, &["rev-parse", &branch]).unwrap();

        // Advance origin: clone is now stale.
        let new_sha = advance_source(tmp.path());
        assert_ne!(original_sha, new_sha);

        // Break origin: resolving the original (already-local) SHA must still
        // work because local rev-parse succeeds without a network call.
        run_git(&clone, &["remote", "set-url", "origin", "/no/such/path"]).unwrap();

        let resolved = resolve_commit(&clone, &original_sha).unwrap();
        assert_eq!(resolved, original_sha);

        // The new SHA from upstream is not in the clone and origin is broken,
        // so nothing can establish whether it exists: the error is
        // retryable, not a terminal "unresolvable", and still names the ref
        // and what went wrong.
        let err = resolve_commit(&clone, &new_sha).unwrap_err();
        assert!(
            err.is_retryable(),
            "a broken origin proves nothing absent: {err:?}"
        );
        let msg = format!("{err}");
        assert!(
            msg.contains(&new_sha),
            "error should name the missing SHA; got: {msg}"
        );
        assert!(
            msg.contains("cannot resolve"),
            "error should say what it could not do; got: {msg}"
        );
        assert!(
            msg.contains("origin could not be asked"),
            "error should say why the name could not be resolved; got: {msg}"
        );
    }

    /// Verify that resolving a ref that exists neither locally nor on origin
    /// produces a clear error message naming the ref and the repo.
    #[test]
    fn resolve_commit_fails_clearly_on_nonexistent_ref() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (_source, clone) = source_and_clone(tmp.path());

        let err = resolve_commit(&clone, "no-such-branch-xyz").unwrap_err();
        let msg = format!("{err}");
        // The error format names the ref and the repo, and describes
        // which resolution attempts were made.
        assert!(
            msg.contains("no-such-branch-xyz"),
            "error should name the bad ref; got: {msg}"
        );
        assert!(
            msg.contains(&clone.display().to_string()),
            "error should name the repo it looked in; got: {msg}"
        );
        assert!(
            msg.contains("Supply a branch name, a tag, or a full commit SHA"),
            "error should state the correction to make; got: {msg}"
        );
    }

    /// A failed ref resolution surfaces as the typed
    /// [`CloneError::UnresolvableRef`] — carrying the offending refspec —
    /// and reports as terminal (`!is_retryable`). This is the one
    /// failure mode callers branch on (fail-fast vs park-and-retry).
    #[test]
    fn unresolvable_ref_is_typed_and_terminal() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let _rd = setup_repo(tmp.path(), "repo", &source);

        let err = Pool::open(tmp.path())
            .repo("repo")
            .resolve("no-such-ref-xyz")
            .expect_err("resolving a bogus ref must fail");

        match &err {
            CloneError::UnresolvableRef { refspec, .. } => {
                assert_eq!(refspec, "no-such-ref-xyz", "variant must carry the refspec");
            }
            other => panic!("expected UnresolvableRef, got {other:?}"),
        }
        assert!(!err.is_retryable(), "an unresolvable ref is terminal");
    }

    /// Failures clone-pool can't prove are permanent land in
    /// [`CloneError::Other`] and report as retryable. (`adopt` of a
    /// nonexistent path is a convenient Other-class failure.)
    #[test]
    fn other_errors_are_retryable() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let _rd = setup_repo(tmp.path(), "repo", &source);

        let err = Pool::open(tmp.path())
            .repo("repo")
            .adopt(tmp.path().join("nope"))
            .expect_err("adopt of a missing path must fail");

        assert!(matches!(err, CloneError::Other(_)), "got {err:?}");
        assert!(
            err.is_retryable(),
            "Other-class errors are not provably terminal"
        );
    }

    /// `CloneError` interoperates with `io::Error` in both directions
    /// (so consumers using `io::Result` or `anyhow` keep working) and
    /// preserves its message through the round-trip.
    #[test]
    fn clone_error_io_error_interop() {
        // Other wraps an io::Error and unwraps back to the same kind.
        let orig = io::Error::new(io::ErrorKind::PermissionDenied, "denied");
        let ce: CloneError = orig.into();
        assert!(ce.is_retryable());
        let back: io::Error = ce.into();
        assert_eq!(back.kind(), io::ErrorKind::PermissionDenied);

        // UnresolvableRef collapses to an io::Error carrying its detail
        // string (kind is the generic "other").
        let ce = CloneError::UnresolvableRef {
            refspec: "abc".into(),
            details: "cannot resolve ref 'abc'".into(),
        };
        let as_io: io::Error = ce.into();
        assert!(as_io.to_string().contains("cannot resolve ref 'abc'"));
    }

    // --- Pool anchor / misrouted-release defense ---

    #[test]
    fn pool_anchor_roundtrip() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rd = tmp.path().join("repo");

        // Absent before any write.
        assert_eq!(read_pool_anchor(&rd).unwrap(), None);

        // Write creates the dir if needed and persists the value.
        write_pool_anchor(&rd, "abc123").unwrap();
        assert_eq!(read_pool_anchor(&rd).unwrap(), Some("abc123".into()));

        // Subsequent writes overwrite.
        write_pool_anchor(&rd, "def456").unwrap();
        assert_eq!(read_pool_anchor(&rd).unwrap(), Some("def456".into()));
    }

    #[test]
    fn allocate_initializes_anchor_to_template_head() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let commit = head_commit(&source_repo(&rd));

        assert_eq!(read_pool_anchor(&rd).unwrap(), None);

        let dest = tmp.path().join("first");
        allocate(&rd, &dest, &commit).unwrap();

        assert_eq!(read_pool_anchor(&rd).unwrap().map(Sha::new), Some(commit));
    }

    #[test]
    fn allocate_does_not_overwrite_existing_anchor() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let commit = head_commit(&source_repo(&rd));

        write_pool_anchor(&rd, "preset-anchor").unwrap();

        let dest = tmp.path().join("first");
        allocate(&rd, &dest, &commit).unwrap();

        assert_eq!(read_pool_anchor(&rd).unwrap(), Some("preset-anchor".into()));
    }

    #[test]
    fn release_rejects_clone_from_unrelated_repo() {
        let tmp = tempfile::TempDir::new().unwrap();

        // Pool A: backed by source A. Add a marker commit so source A's HEAD
        // is a distinct SHA — the test helper produces an "initial" commit
        // whose contents would coincidentally match across the two unrelated
        // sources, defeating the check.
        let dir_a = tmp.path().join("a");
        fs::create_dir(&dir_a).unwrap();
        let source_a = create_source_repo(&dir_a);
        let work_a = dir_a.join("source-work");
        fs::write(work_a.join("a-only.txt"), "marker for A").unwrap();
        run_git(&work_a, &["add", "."]).unwrap();
        run_git(&work_a, &["commit", "--no-verify", "-m", "a-marker"]).unwrap();
        run_git(&work_a, &["push"]).unwrap();
        let rd_a = setup_repo(&dir_a, "repo", &source_a);
        let commit_a = head_commit(&source_repo(&rd_a));
        // Allocate once so the pool's anchor is set to template A's HEAD.
        let warmup = tmp.path().join("warmup");
        allocate(&rd_a, &warmup, &commit_a).unwrap();
        release(&warmup, &rd_a).unwrap();

        // Source B: an unrelated repo. Clone B and try to release it into pool A.
        let dir_b = tmp.path().join("b");
        fs::create_dir(&dir_b).unwrap();
        let source_b = create_source_repo(&dir_b);
        let unrelated = tmp.path().join("unrelated");
        clone_local(&source_b, &unrelated).unwrap();

        let err = release(&unrelated, &rd_a).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("anchor"),
            "error should mention anchor, got: {}",
            err
        );
        // Clone must not be moved on rejection.
        assert!(unrelated.exists());
    }

    /// Anchor check fires before `release` mutates the clone, so a
    /// misrouted clone's untracked files survive the rejection — proving
    /// no `git clean -fd` ran. Regression for the prior ordering that
    /// did reset+clean before checking the anchor.
    #[test]
    fn release_rejects_misrouted_clone_without_mutating_it() {
        let tmp = tempfile::TempDir::new().unwrap();

        // Pool A with a distinct anchor.
        let dir_a = tmp.path().join("a");
        fs::create_dir(&dir_a).unwrap();
        let source_a = create_source_repo(&dir_a);
        let work_a = dir_a.join("source-work");
        fs::write(work_a.join("a-only.txt"), "marker for A").unwrap();
        run_git(&work_a, &["add", "."]).unwrap();
        run_git(&work_a, &["commit", "--no-verify", "-m", "a-marker"]).unwrap();
        run_git(&work_a, &["push"]).unwrap();
        let rd_a = setup_repo(&dir_a, "repo", &source_a);
        let warmup = tmp.path().join("warmup");
        let commit_a = head_commit(&source_repo(&rd_a));
        allocate(&rd_a, &warmup, &commit_a).unwrap();
        release(&warmup, &rd_a).unwrap();

        // Misrouted clone from an unrelated repo, with an untracked file
        // a clean -fd would wipe.
        let dir_b = tmp.path().join("b");
        fs::create_dir(&dir_b).unwrap();
        let source_b = create_source_repo(&dir_b);
        let unrelated = tmp.path().join("unrelated");
        clone_local(&source_b, &unrelated).unwrap();
        let untracked = unrelated.join("scratch.txt");
        fs::write(&untracked, "would be wiped by clean -fd").unwrap();

        let err = release(&unrelated, &rd_a).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(
            untracked.exists(),
            "untracked file must survive — anchor check should reject \
             before reset/clean runs",
        );
    }

    /// `reset_to`/`release` use `git clean -fd` (not `-fdx`), so a slot's
    /// gitignored build cache (e.g. `target/`) survives recycle: re-allocating
    /// hands the next job the prior artifacts, not a cold tree — the whole
    /// point of a warm clone pool. Regression for the `-fdx` that wiped it.
    #[test]
    fn recycled_slot_preserves_ignored_build_artifacts() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let commit = head_commit(&source_repo(&rd));

        // Allocate; mark a build-output dir ignored via `.git/info/exclude`
        // (it lives in `.git`, so it survives reset/clean and the slot
        // rename), then drop a cached artifact in it.
        let s1 = tmp.path().join("s1");
        allocate(&rd, &s1, &commit).unwrap();
        fs::write(s1.join(".git/info/exclude"), "/build-out/\n").unwrap();
        fs::create_dir_all(s1.join("build-out")).unwrap();
        fs::write(s1.join("build-out").join("cached.o"), "artifact").unwrap();
        release(&s1, &rd).unwrap();

        // Re-allocate at the same commit reuses the recycled slot, which must
        // still carry the ignored artifact.
        let s2 = tmp.path().join("s2");
        allocate(&rd, &s2, &commit).unwrap();
        assert!(
            s2.join("build-out").join("cached.o").exists(),
            "gitignored build artifact must survive recycle (clean -fd, not -fdx)",
        );
    }

    #[test]
    fn release_accepts_related_clone_after_anchor_set() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let commit = head_commit(&source_repo(&rd));

        // First allocate sets the anchor; release returns the clone.
        let s1 = tmp.path().join("s1");
        allocate(&rd, &s1, &commit).unwrap();
        release(&s1, &rd).unwrap();

        // A fresh allocate + release on the same pool must still succeed.
        let s2 = tmp.path().join("s2");
        allocate(&rd, &s2, &commit).unwrap();
        release(&s2, &rd).unwrap();
    }

    #[test]
    fn release_without_anchor_is_permissive() {
        // Back-compat: pools created without going through `allocate` (e.g. by
        // external callers managing clones manually) have no anchor file, and
        // `release` must not block them.
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();

        let rd = tmp.path().join("repo");
        assert_eq!(read_pool_anchor(&rd).unwrap(), None);

        release(&clone, &rd).unwrap();
        assert!(clones_dir(&rd).join("0").exists());
    }
    use std::process::Stdio;

    /// Count `.json` allocation-record files under `<repo_dir>/allocated`.
    fn count_records(alloc_dir: &Path) -> usize {
        if !alloc_dir.exists() {
            return 0;
        }
        std::fs::read_dir(alloc_dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| {
                e.file_name()
                    .to_str()
                    .map(|s| s.ends_with(".json") && !s.starts_with('.'))
                    .unwrap_or(false)
            })
            .count()
    }

    #[test]
    fn allocate_writes_record_with_current_pid() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "myrepo", &source);
        let commit = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("live");
        allocate(&rd, &dest, &commit).unwrap();

        let alloc = allocated_dir(&rd);
        assert_eq!(count_records(&alloc), 1);

        let mut entries = std::fs::read_dir(&alloc)
            .unwrap()
            .filter_map(|e| e.ok())
            .collect::<Vec<_>>();
        assert_eq!(entries.len(), 1);
        let path = entries.pop().unwrap().path();
        let record = read_allocation_record(&path).unwrap();
        assert_eq!(record.pid, std::process::id());
        assert_eq!(Sha::new(record.base_commit.clone()), commit);
        assert_eq!(
            std::fs::canonicalize(&record.dest_path).unwrap(),
            std::fs::canonicalize(&dest).unwrap(),
        );
        assert!(record.allocated_at > 0);
    }

    #[test]
    fn release_removes_allocation_record() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "myrepo", &source);
        let commit = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("live");
        allocate(&rd, &dest, &commit).unwrap();
        assert_eq!(count_records(&allocated_dir(&rd)), 1);

        release(&dest, &rd).unwrap();
        assert_eq!(count_records(&allocated_dir(&rd)), 0);
    }

    #[test]
    fn is_process_alive_current_pid_is_alive() {
        assert!(is_process_alive(std::process::id()));
    }

    #[test]
    fn is_process_alive_impossible_pid_is_dead() {
        // u32::MAX / 4 is far outside the default pid_max range.
        assert!(!is_process_alive(u32::MAX / 4));
    }

    #[test]
    fn reclaim_orphans_skips_live_allocations() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "myrepo", &source);
        let commit = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("live");
        allocate(&rd, &dest, &commit).unwrap();

        let count = reclaim_orphans_in(&rd, tmp.path()).unwrap();
        assert_eq!(count, 0);
        // Allocation and record both still present.
        assert!(dest.exists());
        assert_eq!(count_records(&allocated_dir(&rd)), 1);
    }

    /// Helper: write an allocation record by hand with an arbitrary
    /// PID. Used by the orphan-reclaim tests — we can't easily
    /// arrange for `allocate` itself to run under a dead PID.
    fn write_record_with_pid(repo_dir: &Path, dest: &Path, commit: impl AsRef<str>, pid: u32) {
        let commit = commit.as_ref();
        let alloc_dir = allocated_dir(repo_dir);
        std::fs::create_dir_all(&alloc_dir).unwrap();
        let slot = slot_id_for(dest);
        let target = alloc_dir.join(format!("{}.json", slot));
        let envelope = AllocationEnvelope {
            schema_version: ALLOCATION_RECORD_SCHEMA_VERSION,
            record: AllocationRecord {
                pid,
                dest_path: dest.to_path_buf(),
                allocated_at: now_unix_secs(),
                base_commit: commit.to_string(),
            },
        };
        std::fs::write(&target, serde_json::to_vec_pretty(&envelope).unwrap()).unwrap();
    }

    /// Helper: spawn a short-lived child process, return its PID
    /// after waiting for it to exit. The returned PID is guaranteed
    /// not alive (at least until the kernel reuses it — in practice
    /// this is fine in a test harness).
    fn dead_pid() -> u32 {
        let mut child = Command::new("true")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    /// Count numbered slot subdirectories under `<repo_dir>/clones`.
    fn count_slots(rd: &Path) -> usize {
        let cd = clones_dir(rd);
        if !cd.exists() {
            return 0;
        }
        std::fs::read_dir(&cd)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
            .count()
    }

    #[test]
    fn reclaim_orphans_reclaims_dead_owner() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "myrepo", &source);
        let commit = head_commit(&source_repo(&rd));

        // Materialize a clone that we'll pretend a dead process owned.
        let dest = tmp.path().join("orphan");
        clone_local(&source_repo(&rd), &dest).unwrap();
        let dead = dead_pid();
        write_record_with_pid(&rd, &dest, &commit, dead);

        let count = reclaim_orphans_in(&rd, tmp.path()).unwrap();
        assert_eq!(count, 1);
        assert!(!dest.exists(), "clone must be renamed back into the pool");
        assert_eq!(count_records(&allocated_dir(&rd)), 0);
        // Exactly one slot showed up in `<repo_dir>/clones/`.
        assert_eq!(count_slots(&rd), 1);
    }

    #[test]
    fn reclaim_orphans_force_cleans_dirty_clone() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "myrepo", &source);
        let commit = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("dirty-orphan");
        clone_local(&source_repo(&rd), &dest).unwrap();

        // Seed an uncommitted modification + an untracked file. A
        // plain `release` would refuse to reclaim this clone — the
        // point of this test is that `reclaim_orphans_in` does.
        std::fs::write(dest.join("README.md"), "modified").unwrap();
        std::fs::write(dest.join("scratch.bin"), "junk").unwrap();
        Command::new("git")
            .args(["add", "README.md"])
            .current_dir(&dest)
            .output()
            .unwrap();

        write_record_with_pid(&rd, &dest, &commit, dead_pid());

        let count = reclaim_orphans_in(&rd, tmp.path()).unwrap();
        assert_eq!(count, 1);

        // The reclaimed slot must be clean, containing only the
        // original tree.
        let cd = clones_dir(&rd);
        let slots: Vec<_> = std::fs::read_dir(&cd)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().unwrap().is_dir())
            .collect();
        assert_eq!(slots.len(), 1);
        let slot = slots.into_iter().next().unwrap().path();
        assert!(is_clean(&slot).unwrap(), "reclaimed slot must be clean");
        assert!(
            !slot.join("scratch.bin").exists(),
            "untracked file must be cleaned"
        );
        let readme = std::fs::read_to_string(slot.join("README.md")).unwrap();
        assert_eq!(readme, "# Test\n", "tracked modifications must be reverted");
    }

    #[test]
    fn reclaim_orphans_mixed_live_and_dead() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "myrepo", &source);
        let commit = head_commit(&source_repo(&rd));

        // Live allocation through the real API.
        let live = tmp.path().join("live");
        allocate(&rd, &live, &commit).unwrap();

        // Three hand-crafted dead orphans.
        for i in 0..3 {
            let dest = tmp.path().join(format!("orphan-{i}"));
            clone_local(&source_repo(&rd), &dest).unwrap();
            write_record_with_pid(&rd, &dest, &commit, dead_pid());
        }

        let count = reclaim_orphans_in(&rd, tmp.path()).unwrap();
        assert_eq!(count, 3);
        // Live allocation untouched.
        assert!(live.exists());
        assert_eq!(count_records(&allocated_dir(&rd)), 1);
        assert_eq!(count_slots(&rd), 3);
    }

    /// The scope filter is the whole point of the API: a dead-PID orphan
    /// whose destination lies *outside* the scope must be left untouched
    /// — record intact, directory intact — so a reclaim sweep of one
    /// subtree can't clobber another subtree's clones (e.g. an in-flight
    /// workflow whose OS process died but whose logical run lives on).
    #[test]
    fn reclaim_orphans_in_skips_out_of_scope_orphans() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "myrepo", &source);
        let commit = head_commit(&source_repo(&rd));

        // Two dead orphans in sibling subtrees.
        let in_scope = tmp.path().join("scope-a/clone");
        let out_scope = tmp.path().join("scope-b/clone");
        for dest in [&in_scope, &out_scope] {
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            clone_local(&source_repo(&rd), dest).unwrap();
            write_record_with_pid(&rd, dest, &commit, dead_pid());
        }
        assert_eq!(count_records(&allocated_dir(&rd)), 2);

        // Reclaim only scope-a.
        let count = reclaim_orphans_in(&rd, &tmp.path().join("scope-a")).unwrap();
        assert_eq!(count, 1, "only the in-scope orphan is processed");

        // In-scope orphan reclaimed: directory gone, record dropped.
        assert!(!in_scope.exists());
        // Out-of-scope orphan fully preserved: directory and record both
        // intact even though its PID is dead.
        assert!(out_scope.exists(), "out-of-scope clone must survive");
        assert_eq!(
            count_records(&allocated_dir(&rd)),
            1,
            "out-of-scope record must survive"
        );
        assert_eq!(count_slots(&rd), 1, "only the in-scope clone recycled");
    }

    #[test]
    fn reclaim_orphans_with_no_records_dir_is_ok() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rd = tmp.path().join("myrepo");
        std::fs::create_dir_all(&rd).unwrap();
        let count = reclaim_orphans_in(&rd, tmp.path()).unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn reclaim_orphans_handles_vanished_clone_dest() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "myrepo", &source);
        let commit = head_commit(&source_repo(&rd));

        // Hand-write a record whose `dest_path` doesn't exist on
        // disk — eg. an allocation whose owner crashed after clearing
        // the clone but before clearing its record. The reclaim
        // should drop the record without erroring.
        let phantom = tmp.path().join("ghost");
        write_record_with_pid(&rd, &phantom, &commit, dead_pid());

        let count = reclaim_orphans_in(&rd, tmp.path()).unwrap();
        assert_eq!(count, 1);
        assert_eq!(count_records(&allocated_dir(&rd)), 0);
    }

    #[test]
    fn reclaim_orphans_errors_on_schema_mismatch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rd = tmp.path().join("myrepo");
        let alloc = allocated_dir(&rd);
        std::fs::create_dir_all(&alloc).unwrap();
        let record = serde_json::json!({
            "schema_version": ALLOCATION_RECORD_SCHEMA_VERSION + 1,
            "pid": 1,
            "dest_path": "/nope",
            "allocated_at": 0,
            "base_commit": "00",
        });
        std::fs::write(alloc.join("bogus.json"), record.to_string()).unwrap();

        let err = reclaim_orphans_in(&rd, tmp.path()).unwrap_err();
        assert!(
            err.to_string().contains("schema_version"),
            "expected schema_version error, got: {err}",
        );
    }

    /// A half-materialized `dest` (created but not a valid git tree —
    /// e.g. the owning process crashed mid-`clone_local`) must be
    /// force-removed by `reclaim_orphans_in` rather than failing the pass.
    /// Without this, a crashed allocate that pre-wrote its record would
    /// leak the `dest` directory permanently.
    #[test]
    fn reclaim_orphans_force_removes_half_materialized_dest() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rd = tmp.path().join("myrepo");

        // Build a record + a non-git directory at dest_path. The record
        // points at a dir that exists but has no `.git` — exactly the
        // shape a mid-clone_local crash leaves behind.
        let half = tmp.path().join("half-clone");
        std::fs::create_dir_all(&half).unwrap();
        std::fs::write(half.join("placeholder"), "garbage").unwrap();
        write_record_with_pid(&rd, &half, "abc123", dead_pid());
        assert!(half.exists());

        let count = reclaim_orphans_in(&rd, tmp.path()).unwrap();
        assert_eq!(count, 1);
        assert!(!half.exists(), "half-materialized dest must be removed");
        assert_eq!(count_records(&allocated_dir(&rd)), 0);
        // No slot was produced — the half-formed clone couldn't be recycled.
        assert_eq!(count_slots(&rd), 0);
    }

    #[test]
    fn slot_id_is_stable_per_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let p = tmp.path().join("clone-xyz");
        std::fs::create_dir_all(&p).unwrap();
        let a = slot_id_for(&p);
        let b = slot_id_for(&p);
        assert_eq!(a, b);
        let q = tmp.path().join("different");
        std::fs::create_dir_all(&q).unwrap();
        assert_ne!(slot_id_for(&p), slot_id_for(&q));
    }

    #[test]
    fn allocate_and_reclaim_concurrent_allocations_do_not_corrupt_pool() {
        // Regression guard: `reclaim_orphans_in` takes the same pool
        // lock as `allocate` / `release`. A reclaim pass that
        // interleaves with a real allocation must still leave the
        // pool in a consistent state.
        use std::sync::Arc;
        use std::thread;

        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = Arc::new(setup_repo(tmp.path(), "myrepo", &source));
        let commit = Arc::new(head_commit(&source_repo(&rd)));

        let n: u32 = 4;
        // Pre-seed N dead-owner orphans.
        for i in 0..n {
            let d = tmp.path().join(format!("orph-{i}"));
            clone_local(&source_repo(&rd), &d).unwrap();
            write_record_with_pid(&rd, &d, commit.as_str(), dead_pid());
        }

        let rd_reclaim = Arc::clone(&rd);
        let scope = tmp.path().to_path_buf();
        let reclaim_handle = thread::spawn(move || reclaim_orphans_in(&rd_reclaim, &scope));

        let rd_live = Arc::clone(&rd);
        let sha = Arc::clone(&commit);
        let dest = tmp.path().join("live-allocated");
        let live_handle = thread::spawn(move || allocate(&rd_live, &dest, sha.as_str()));

        let reclaimed = reclaim_handle.join().unwrap().unwrap();
        live_handle.join().unwrap().unwrap();

        assert_eq!(reclaimed, n as usize);
        // One live record after the dust settles.
        assert_eq!(count_records(&allocated_dir(&rd)), 1);
    }

    /// `clean_clones` removes only `<repo_dir>/clones/`. The anchor, lock,
    /// allocated records, and retain repo must all survive — they are
    /// per-pool state, not per-slot state.
    #[test]
    fn clean_clones_preserves_sibling_state() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "myrepo", &source);
        let commit = head_commit(&source_repo(&rd));

        // Populate every piece of per-repo state.
        let dest = tmp.path().join("session");
        allocate(&rd, &dest, &commit).unwrap();
        // Retain a commit into the mirror's retained refs.
        retain_commits(&dest, &rd, "ns", std::slice::from_ref(&commit)).unwrap();
        release(&dest, &rd).unwrap();
        // After release we have: anchor, lock, the mirror, clones/0, and an
        // empty allocated/.
        assert!(rd.join("anchor").exists());
        assert!(rd.join("lock").exists());
        assert!(source_repo(&rd).exists());
        assert!(clones_dir(&rd).join("0").exists());
        assert!(allocated_dir(&rd).exists());

        clean_clones(&rd).unwrap();

        // Slots gone.
        assert!(!clones_dir(&rd).exists(), "clones dir should be wiped");
        // Everything else still there.
        assert!(rd.join("anchor").exists(), "anchor must survive clean");
        assert!(rd.join("lock").exists(), "lock must survive clean");
        assert!(allocated_dir(&rd).exists(), "allocated/ must survive clean");
        assert!(source_repo(&rd).exists(), "mirror must survive clean");
    }

    /// C5 regression: `allocate` must release the pool lock *before* its
    /// slow finishing phase (`prepare_clone`'s fetch / reset / clean on a
    /// recycled slot, or `clone_local` + reset on a fresh clone). Two
    /// concurrent `allocate` calls should therefore be able to overlap
    /// in their finishing phases — only the brief lock-protected claim
    /// section serializes.
    ///
    /// We prove that by:
    ///
    /// 1. Pre-seeding several recycled slots whose HEAD is *behind* the
    ///    target commit, so each `allocate` is forced into the slower
    ///    fetch-from-template branch of `prepare_clone`.
    /// 2. Spawning N parallel allocators released by a barrier.
    /// 3. From the test thread, probing the pool lock with
    ///    `flock(LOCK_EX|LOCK_NB)` on a tight loop while the allocators
    ///    run.
    ///
    /// If `allocate` held the lock continuously through finishing, the
    /// lock would be busy whenever *any* of the N allocators was still
    /// in flight, and every probe would fail (`EWOULDBLOCK`). In the
    /// new lock scope, the lock is dropped within each `allocate` as
    /// soon as the slot rename completes, so an outside probe must
    /// succeed at least once during the run.
    #[test]
    fn allocate_drops_lock_before_prepare_clone_phase() {
        use std::sync::{Arc, Barrier};
        use std::thread;
        use std::time::{Duration, Instant};

        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = Arc::new(setup_repo(tmp.path(), "repo", &source));
        let template = source_repo(&rd);
        // Pre-seed N recycled slots, each at the template's current HEAD.
        let n: usize = 4;
        for i in 0..n {
            let s = tmp.path().join(format!("seed-{i}"));
            clone_local(&template, &s).unwrap();
            release(&s, &rd).unwrap();
        }

        // Advance the template by one commit so every allocate has to
        // fetch from the template — the recycled slots don't contain
        // `new_commit` yet. This makes `prepare_clone` do real work
        // (the fetch path, not just a no-op reset).
        fs::write(template.join("c5_marker.txt"), "marker").unwrap();
        run_git(&template, &["add", "."]).unwrap();
        run_git(&template, &["commit", "--no-verify", "-m", "advance"]).unwrap();
        let new_commit = Arc::new(head_commit(&template));

        let barrier = Arc::new(Barrier::new(n + 1));
        let mut handles = Vec::with_capacity(n);
        for i in 0..n {
            let rd_i = Arc::clone(&rd);
            let sha_i = Arc::clone(&new_commit);
            let dest_i = tmp.path().join(format!("alloc-{i}"));
            let b = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                b.wait();
                allocate(&rd_i, &dest_i, sha_i.as_str())
            }));
        }

        // Open a separate fd on the pool lock so we can probe it with
        // LOCK_NB without disturbing the worker threads' acquisitions.
        let probe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path(&rd))
            .unwrap();

        // Release the workers and start probing.
        barrier.wait();

        let mut probes_total: u32 = 0;
        let mut probes_succeeded: u32 = 0;
        let probe_deadline = Instant::now() + Duration::from_secs(10);
        loop {
            // SAFETY: `probe` owns the fd for the call's duration.
            let ret = unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
            probes_total += 1;
            if ret == 0 {
                probes_succeeded += 1;
                // Drop the lock so the workers can keep making progress.
                let _ = unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_UN) };
            }
            // Are all workers done? Tear down the probe loop when yes.
            if handles.iter().all(|h| h.is_finished()) {
                break;
            }
            if Instant::now() > probe_deadline {
                panic!("workers did not finish within 10s");
            }
            // Short backoff so we don't pin a core.
            std::thread::sleep(Duration::from_micros(200));
        }

        // Drain results.
        for h in handles {
            h.join().unwrap().unwrap();
        }

        // With the C5 lock scope, the lock is held only for the brief
        // claim phase (~1ms) and free for the longer finishing phase
        // (fetch / reset / clean, tens of ms). Across N concurrent
        // allocators the lock is therefore free for the *majority* of
        // wall time. With the pre-C5 lock-held-throughout behavior,
        // the lock is busy for essentially the entire run window;
        // only the infinitesimal context-switch gap between one
        // worker dropping and the next acquiring is observable, and
        // that yields a small handful of opportunistic probe hits.
        //
        // A success rate above 25% distinguishes the two regimes
        // robustly. The new code typically lands in the 80–95% range
        // on a quiet machine; the old code lands at <5%.
        let success_rate = (probes_succeeded as f64) / (probes_total.max(1) as f64);
        assert!(
            success_rate > 0.25,
            "pool lock was observed busy on {}/{} probes \
             ({:.1}%) during {} concurrent allocate calls. \
             C5 requires the lock be dropped before prepare_clone, \
             so it should be free for most of the run window.",
            probes_total - probes_succeeded,
            probes_total,
            (1.0 - success_rate) * 100.0,
            n
        );

        // Sanity: every allocate produced a dest at the new commit.
        for i in 0..n {
            let dest = tmp.path().join(format!("alloc-{i}"));
            assert!(dest.exists(), "alloc-{i} dest must exist");
            assert_eq!(
                head_commit(&dest),
                *new_commit,
                "alloc-{i} must be at the new commit"
            );
        }
        assert_eq!(count_records(&allocated_dir(&rd)), n);
    }

    // -----------------------------------------------------------------
    // Refname (non-sha) coverage for commit-or-refname functions.
    //
    // The functions below accept a "commit" that may be a 40-hex sha or
    // a symbolic refname (branch, tag, HEAD). Most existing tests pass a
    // sha; these exercise a branch name so a regression that only works
    // for a literal sha is caught.
    // -----------------------------------------------------------------

    /// `has_commit` accepts a branch name and reports presence by
    /// resolving the ref, not just an object-id lookup: a branch the
    /// repo carries resolves to `Ok(true)`.
    #[test]
    fn has_commit_accepts_existing_branch_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let branch = source_default_branch(&source);

        assert!(
            has_commit(&clone, &branch).unwrap(),
            "a branch the repo carries must resolve to present"
        );
        assert!(
            has_commit(&clone, "HEAD").unwrap(),
            "HEAD must resolve to present"
        );
    }

    /// A *nonexistent* refname makes `git cat-file -e` exit 128 ("Not a
    /// valid object name"), which `has_commit` surfaces as `Err` — it
    /// must not collapse a failed refname lookup into the `Ok(false)`
    /// reserved for a genuinely-absent object (the exit-1 case for a
    /// well-formed but missing sha). This is the distinction that keeps
    /// a refname probe failure from masquerading as "commit absent".
    #[test]
    fn has_commit_errors_on_nonexistent_refname() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();

        // A well-formed-but-absent sha is a genuine absence: Ok(false).
        assert!(
            !has_commit(&clone, "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef").unwrap(),
            "a missing 40-hex sha is a genuine absence (exit 1 → Ok(false))"
        );
        // A nonexistent refname is exit 128, not exit 1 → Err.
        let err = has_commit(&clone, "no-such-branch-xyz")
            .expect_err("a nonexistent refname must surface as Err, not Ok(false)");
        assert_eq!(err.kind(), io::ErrorKind::Other);
    }

    /// `reset_to` accepts a branch name and checks the working tree out
    /// at that branch's tip in the clone's own object database (the
    /// local, no-fetch contract this function documents).
    #[test]
    fn reset_to_accepts_branch_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let branch = source_default_branch(&source);
        let branch_tip = head_commit(&clone);

        fs::write(clone.join("README.md"), "modified").unwrap();
        fs::write(clone.join("scratch.txt"), "scratch").unwrap();

        reset_to(&clone, &branch).unwrap();

        assert!(is_clean(&clone).unwrap(), "reset_to cleans the worktree");
        assert!(!clone.join("scratch.txt").exists());
        assert_eq!(
            head_commit(&clone),
            branch_tip,
            "reset_to resolves the branch name to its tip and detaches there",
        );
        // Detached HEAD, not on the branch.
        let head_ref = git_output(&clone, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();
        assert_eq!(head_ref, "HEAD", "reset_to detaches HEAD");
    }

    /// `reset_to` with a branch name resolves against the *clone's own*
    /// branch tip, not origin. The clone's local label is the contract
    /// (this function does no fetching by design); advancing origin out
    /// from under it must not change where `reset_to(branch)` lands.
    #[test]
    fn reset_to_branch_uses_local_label_not_advanced_origin() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let branch = source_default_branch(&source);
        let local_label = head_commit(&clone);

        // Advance origin without fetching into the clone: its local
        // branch label is now stale relative to upstream.
        let new_tip = Sha::new(advance_source(tmp.path()));
        assert_ne!(local_label, new_tip, "precondition: origin advanced");

        reset_to(&clone, &branch).unwrap();
        assert_eq!(
            head_commit(&clone),
            local_label,
            "reset_to is a local, no-fetch operation: it lands at the \
             clone's own branch tip, not origin's advanced tip",
        );
    }

    /// `reuse_at` accepts a branch name. The clone already carries the
    /// branch ref, so no fetch is needed and the handle is rebased onto
    /// the local branch tip in place.
    #[test]
    fn reuse_at_accepts_branch_name() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));
        let branch = source_default_branch(&source);

        let dest = tmp.path().join("alloc");
        let clone = Pool::open(tmp.path())
            .repo("repo")
            .allocate(&dest, &base)
            .unwrap();

        fs::write(dest.join("dirty.txt"), "scratch").unwrap();
        assert!(!clone.is_clean().unwrap(), "precondition: dirty");

        clone.reuse_at(&branch).unwrap();

        assert!(clone.is_clean().unwrap(), "reuse_at leaves a clean tree");
        assert_eq!(
            clone.head().unwrap(),
            base,
            "reuse_at resolves the branch name to the clone's branch tip",
        );
        assert_eq!(clone.path(), dest, "reuse_at does not rename the clone");
    }

    /// `RepoPool::resolve` / `AllocatedClone::resolve` canonicalize a
    /// branch name to its commit sha (not the input string), the
    /// behavior `reset_to`/`allocate` rely on downstream.
    #[test]
    fn resolve_canonicalizes_branch_name_to_sha() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));
        let branch = source_default_branch(&source);
        let repo = Pool::open(tmp.path()).repo("repo");

        // RepoPool::resolve against the template.
        assert_eq!(
            repo.resolve(&branch).unwrap(),
            base,
            "RepoPool::resolve must canonicalize the branch name to its sha",
        );

        // AllocatedClone::resolve against the clone.
        let dest = tmp.path().join("alloc");
        let clone = repo.allocate(&dest, &base).unwrap();
        assert_eq!(
            clone.resolve(&branch).unwrap(),
            base,
            "AllocatedClone::resolve must canonicalize the branch name to its sha",
        );
    }

    /// `reuse_at` must release the pool lock *before* its fetch/reset
    /// phase, exactly as `allocate` does. The two `git fetch` calls plus
    /// `reset_to` touch only the live clone's own working tree and object
    /// store (the template and retain repo are read as remotes), so a
    /// slow upstream during that work must not stall concurrent pool
    /// operations on the same pool.
    ///
    /// We prove it by:
    ///
    /// 1. Installing a `uploadpack.packObjectsHook` that sleeps for a
    ///    fixed window when fetched from the pool's template — making
    ///    `reuse_at`'s template fetch deterministically slow. The hook is
    ///    scoped to a sentinel file in the template's git dir, so it only
    ///    affects this pool's template and leaves every other repo's
    ///    fetch untouched.
    /// 2. Advancing the template past the clone's commit so `reuse_at`
    ///    is forced down the fetch path (the slow hook fires).
    /// 3. Running `reuse_at` in a worker thread and, from the test
    ///    thread, probing the pool lock with `flock(LOCK_EX|LOCK_NB)` on
    ///    a tight loop while the worker runs.
    ///
    /// If `reuse_at` held the lock across its fetch, the lock would be
    /// busy for the whole multi-second fetch window and nearly every
    /// probe would fail (`EWOULDBLOCK`). With the claim-then-release
    /// scope, the lock is dropped after the brief anchor check, so an
    /// outside probe succeeds for the overwhelming majority of the run.
    #[test]
    fn reuse_at_drops_lock_before_fetch_phase() {
        run_isolated("tests::reuse_at_drops_lock_before_fetch_phase", || {
            use std::os::unix::fs::PermissionsExt;
            use std::sync::{Arc, Barrier};
            use std::thread;
            use std::time::{Duration, Instant};

            let tmp = tempfile::TempDir::new().unwrap();
            let source = create_source_repo(tmp.path());
            let rd = Arc::new(setup_repo(tmp.path(), "repo", &source));
            let template = source_repo(&rd);

            // A pack-objects hook that sleeps only when the served repo
            // carries the sentinel. `packObjectsHook` is honored solely from
            // protected configuration, so we deliver it via GIT_CONFIG_GLOBAL
            // (an env file is protected scope). The hook runs with cwd =
            // served git dir, so the sentinel check keys off the template's
            // own git dir: every other repo's fetch falls straight through to
            // `exec "$@"`, even though the config is process-global.
            let hook = tmp.path().join("slow-pack-hook.sh");
            fs::write(
                &hook,
                "#!/bin/sh\nif [ -f \"$(pwd)/slow-fetch-sentinel\" ]; then sleep 2; fi\nexec \"$@\"\n",
            )
            .unwrap();
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
            let global_cfg = tmp.path().join("global.gitconfig");
            fs::write(
                &global_cfg,
                format!("[uploadpack]\n\tpackObjectsHook = {}\n", hook.display()),
            )
            .unwrap();
            // Arm the hook for *this* template only. A non-bare clone keeps
            // its git dir under `<template>/.git`, which is the hook's cwd.
            let sentinel = template.join(".git").join("slow-fetch-sentinel");
            fs::write(&sentinel, b"").unwrap();
            // `GIT_CONFIG_GLOBAL` is process-global, so this test runs in its own
            // child process (`run_isolated`) where no other test can see it. The
            // guard restores the variable's previous value on exit, panics
            // included.
            struct GitConfigGlobalGuard(Option<std::ffi::OsString>);
            impl Drop for GitConfigGlobalGuard {
                fn drop(&mut self) {
                    match self.0.take() {
                        Some(prev) => std::env::set_var("GIT_CONFIG_GLOBAL", prev),
                        None => std::env::remove_var("GIT_CONFIG_GLOBAL"),
                    }
                }
            }
            let _git_config_guard = GitConfigGlobalGuard(std::env::var_os("GIT_CONFIG_GLOBAL"));
            std::env::set_var("GIT_CONFIG_GLOBAL", &global_cfg);

            // Allocate a live clone at the template's current HEAD.
            let base = head_commit(&template);
            let clone_dir = tmp.path().join("live-clone");
            allocate(&rd, &clone_dir, base.as_str()).unwrap();

            // Advance the template by a commit so `reuse_at` must fetch the
            // new commit — driving it through the slow hook.
            run_git(&template, &["config", "user.email", "test@test.com"]).unwrap();
            run_git(&template, &["config", "user.name", "Test"]).unwrap();
            fs::write(template.join("advance.txt"), "advance").unwrap();
            run_git(&template, &["add", "."]).unwrap();
            run_git(&template, &["commit", "--no-verify", "-m", "advance"]).unwrap();
            let new_commit = Arc::new(head_commit(&template));
            assert!(
                !has_commit(&clone_dir, new_commit.as_str()).unwrap(),
                "fixture: clone must not yet have the new commit",
            );

            // Run reuse_at in a worker, released by a barrier so the test
            // thread starts probing at the same moment.
            let barrier = Arc::new(Barrier::new(2));
            let rd_worker = Arc::clone(&rd);
            let sha_worker = Arc::clone(&new_commit);
            let clone_worker = clone_dir.clone();
            let b = Arc::clone(&barrier);
            let worker = thread::spawn(move || {
                b.wait();
                reuse_at(&clone_worker, &rd_worker, sha_worker.as_str())
            });

            // Separate fd on the pool lock for non-blocking probing.
            let probe = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .open(lock_path(&rd))
                .unwrap();

            barrier.wait();

            let mut probes_total: u32 = 0;
            let mut probes_succeeded: u32 = 0;
            let probe_deadline = Instant::now() + Duration::from_secs(15);
            loop {
                // SAFETY: `probe` owns the fd for the call's duration.
                let ret = unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                probes_total += 1;
                if ret == 0 {
                    probes_succeeded += 1;
                    let _ = unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_UN) };
                }
                if worker.is_finished() {
                    break;
                }
                if Instant::now() > probe_deadline {
                    panic!("reuse_at worker did not finish within 15s");
                }
                std::thread::sleep(Duration::from_micros(200));
            }

            worker.join().unwrap().unwrap();
            // GIT_CONFIG_GLOBAL is cleared by `_git_config_guard` on scope exit
            // (panic-safe), so it is not removed inline here.

            // With the claim-then-release scope the lock is held only for the
            // brief anchor check (~1ms) and free for the multi-second fetch
            // window, so probes succeed for the overwhelming majority of the
            // run. Under the old lock-held-throughout behavior the lock is
            // busy for the entire ~2s fetch and nearly every probe fails.
            let success_rate = (probes_succeeded as f64) / (probes_total.max(1) as f64);
            assert!(
                success_rate > 0.5,
                "pool lock was observed busy on {}/{} probes ({:.1}%) while \
                 reuse_at ran a slow fetch. The fetch must run lock-free, so \
                 the lock should be free for nearly the whole window.",
                probes_total - probes_succeeded,
                probes_total,
                (1.0 - success_rate) * 100.0,
            );

            // Sanity: reuse_at actually landed the new commit in place.
            assert_eq!(
                head_commit(&clone_dir),
                *new_commit,
                "reuse_at must leave the clone at the new commit",
            );
            assert!(
                clone_dir.exists(),
                "reuse_at must not rename the clone directory",
            );
        });
    }

    /// `read_worktree` must release the pool lock *before* resolving the
    /// branch tip against origin: that resolution is what does origin
    /// network I/O (`resolve_input_to_sha`'s ls-remote and, on a miss, its
    /// sha-direct fetch), and the pool lock otherwise serializes every
    /// allocation in the pool, so holding it across that round-trip would
    /// stall all of them on one manager opening a read view.
    ///
    /// Proven the same way as `reuse_at_drops_lock_before_fetch_phase`:
    /// install a `packObjectsHook` that sleeps for a fixed window when the
    /// pool's origin serves a fetch, advance origin past the mirror's
    /// locally-known tip so resolution is forced down the fetch path (the
    /// slow hook fires), run `read_worktree` in a worker thread, and probe
    /// the pool lock with `flock(LOCK_EX|LOCK_NB)` from the test thread
    /// while the worker runs. If resolution held the lock, the lock would
    /// be busy for the whole sleep window and nearly every probe would
    /// fail; with resolution hoisted above the lock, probes succeed for
    /// the overwhelming majority of the run.
    #[test]
    fn read_worktree_drops_lock_before_resolve_phase() {
        run_isolated(
            "tests::read_worktree_drops_lock_before_resolve_phase",
            || {
                use std::os::unix::fs::PermissionsExt;
                use std::sync::{Arc, Barrier};
                use std::thread;
                use std::time::{Duration, Instant};

                let tmp = tempfile::TempDir::new().unwrap();
                let source = create_source_repo(tmp.path());
                let rd = Arc::new(init_mirror(tmp.path(), "repo", &source));
                let branch = source_default_branch(&source);

                // A pack-objects hook that sleeps only when the served repo
                // carries the sentinel. `packObjectsHook` is honored solely from
                // protected configuration, so we deliver it via GIT_CONFIG_GLOBAL
                // (an env file is protected scope). The hook runs with cwd = the
                // served git dir; `source` is bare, so it *is* its own git dir and
                // the sentinel lives at its root.
                let hook = tmp.path().join("slow-pack-hook.sh");
                fs::write(
                &hook,
                "#!/bin/sh\nif [ -f \"$(pwd)/slow-fetch-sentinel\" ]; then sleep 2; fi\nexec \"$@\"\n",
            )
            .unwrap();
                fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
                let global_cfg = tmp.path().join("global.gitconfig");
                fs::write(
                    &global_cfg,
                    format!("[uploadpack]\n\tpackObjectsHook = {}\n", hook.display()),
                )
                .unwrap();
                let sentinel = source.join("slow-fetch-sentinel");
                fs::write(&sentinel, b"").unwrap();
                // `GIT_CONFIG_GLOBAL` is process-global, so this test runs in its own
                // child process (`run_isolated`) where no other test can see it. The
                // guard restores the variable's previous value on exit, panics
                // included.
                struct GitConfigGlobalGuard(Option<std::ffi::OsString>);
                impl Drop for GitConfigGlobalGuard {
                    fn drop(&mut self) {
                        match self.0.take() {
                            Some(prev) => std::env::set_var("GIT_CONFIG_GLOBAL", prev),
                            None => std::env::remove_var("GIT_CONFIG_GLOBAL"),
                        }
                    }
                }
                let _git_config_guard = GitConfigGlobalGuard(std::env::var_os("GIT_CONFIG_GLOBAL"));
                std::env::set_var("GIT_CONFIG_GLOBAL", &global_cfg);

                // Advance origin by a commit so the mirror's cached tip is stale
                // and `read_worktree`'s resolve step must fetch the new commit —
                // driving it through the slow hook.
                let work = tmp.path().join("source-work");
                fs::write(work.join("advance.txt"), "advance").unwrap();
                run_git(&work, &["add", "."]).unwrap();
                run_git(&work, &["commit", "--no-verify", "-m", "advance"]).unwrap();
                run_git(&work, &["push"]).unwrap();
                let new_commit = Arc::new(head_commit(&work));

                // Run read_worktree in a worker, released by a barrier so the test
                // thread starts probing at the same moment.
                let barrier = Arc::new(Barrier::new(2));
                let rd_worker = Arc::clone(&rd);
                let branch_worker = branch.clone();
                let b = Arc::clone(&barrier);
                let worker = thread::spawn(move || {
                    b.wait();
                    read_worktree(&rd_worker, &branch_worker, "owner-1")
                });

                // Separate fd on the pool lock for non-blocking probing.
                let probe = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .open(lock_path(&rd))
                    .unwrap();

                barrier.wait();

                let mut probes_total: u32 = 0;
                let mut probes_succeeded: u32 = 0;
                let probe_deadline = Instant::now() + Duration::from_secs(15);
                loop {
                    // SAFETY: `probe` owns the fd for the call's duration.
                    let ret =
                        unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
                    probes_total += 1;
                    if ret == 0 {
                        probes_succeeded += 1;
                        let _ = unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_UN) };
                    }
                    if worker.is_finished() {
                        break;
                    }
                    if Instant::now() > probe_deadline {
                        panic!("read_worktree worker did not finish within 15s");
                    }
                    std::thread::sleep(Duration::from_micros(200));
                }

                let worktree = worker.join().unwrap().unwrap();
                // GIT_CONFIG_GLOBAL is cleared by `_git_config_guard` on scope exit
                // (panic-safe), so it is not removed inline here.

                let success_rate = (probes_succeeded as f64) / (probes_total.max(1) as f64);
                assert!(
                    success_rate > 0.5,
                    "pool lock was observed busy on {}/{} probes ({:.1}%) while \
                 read_worktree resolved the branch tip against origin. That \
                 resolution must run lock-free, so the lock should be free for \
                 nearly the whole window.",
                    probes_total - probes_succeeded,
                    probes_total,
                    (1.0 - success_rate) * 100.0,
                );

                // Sanity: read_worktree actually landed at the new commit.
                assert_eq!(
                    head_commit(&worktree),
                    *new_commit,
                    "read_worktree must check out the resolved origin tip",
                );
            },
        );
    }

    /// A fault on the slot-restore path must annotate the finishing
    /// error, never replace it.
    ///
    /// `materialize_allocation`'s RecycledSlot arm restores the
    /// half-claimed slot when finishing fails. Restoration is four
    /// fallible steps — lock, `create_dir_all`, `next_slot_index`,
    /// `rename` — and each one is a *second, independent* fault that
    /// says nothing about whether the refspec that started this
    /// resolves. Any of them erasing the finishing verdict turns a
    /// terminal `UnresolvableRef` into a retryable `Other`, and the
    /// caller burns its whole retry budget on a ref that resolves
    /// nowhere.
    ///
    /// This exercises the pre-rename steps by making `clones/` a
    /// regular file, so `create_dir_all` fails with `NotADirectory`
    /// before the rename is reached. The integration test
    /// `unresolvable_input_is_terminal_through_a_recycled_slot` covers
    /// the same arm end-to-end through `allocate`; the second fault
    /// has to be injected mid-call, which only a direct call to
    /// `materialize_allocation` can stage.
    #[test]
    fn restore_failure_before_the_rename_preserves_the_terminal_verdict() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let repo_dir = setup_repo(tmp.path(), "myrepo", &source);

        // What a RecycledSlot claim means on disk: `take_free_slot`
        // has already renamed a slot out of `clones/` into `dest`.
        let dest = tmp.path().join("dest");
        clone_local(&source_repo(&repo_dir), &dest).unwrap();

        // The second fault. `clones/` is where the slot must be put
        // back; a regular file there fails the restore's
        // `create_dir_all`.
        std::fs::write(clones_dir(&repo_dir), b"not a directory").unwrap();

        let err = materialize_allocation(
            &source_repo(&repo_dir),
            &repo_dir,
            &dest,
            "8f2e0f2",
            &AllocationClaim::RecycledSlot,
        )
        .expect_err("an unresolvable commit-ish must not materialize");

        assert!(
            matches!(err, CloneError::UnresolvableRef { .. }),
            "a failed slot restore must not replace the finishing \
             verdict; expected UnresolvableRef, got {err:?}",
        );
        assert!(
            !err.is_retryable(),
            "a failed slot restore must not make an unresolvable ref \
             look retryable, got {err:?}",
        );
        assert!(
            format!("{err}").contains("clones"),
            "the restore failure must still be reported to the \
             operator alongside the finishing error, got {err}",
        );
    }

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
}

#[cfg(test)]
mod import_tests {
    use super::*;

    fn commit(dir: &Path, msg: &str) -> String {
        run_git(
            dir,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                msg,
            ],
        )
        .unwrap();
        git_output(dir, &["rev-parse", "HEAD"]).unwrap()
    }

    /// `import_sha` refuses to hand the mirror a history it cannot walk,
    /// independently of how the source came to be incomplete. The source
    /// here is shallow and never deepened — the case `ensure_source_complete`
    /// guards before import — so this proves the import's own check, which
    /// also covers incompleteness no shallow probe can see.
    #[test]
    fn import_sha_refuses_a_history_the_mirror_cannot_walk() {
        let tmp = tempfile::TempDir::new().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        run_git(&work, &["init", "-q", "-b", "main"]).unwrap();
        let c1 = commit(&work, "c1");
        commit(&work, "c2");
        commit(&work, "c3");

        // The mirror holds only c1.
        let mirror = tmp.path().join("mirror.git");
        run_git(
            tmp.path(),
            &["init", "-q", "--bare", mirror.to_str().unwrap()],
        )
        .unwrap();
        run_git(
            &mirror,
            &[
                "fetch",
                "-q",
                work.to_str().unwrap(),
                &format!("{c1}:refs/heads/main"),
            ],
        )
        .unwrap();

        // A shallow source holding only c3, plus a new commit on top.
        let source = tmp.path().join("source");
        run_git(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--depth",
                "1",
                &format!("file://{}", work.display()),
                source.to_str().unwrap(),
            ],
        )
        .unwrap();
        let wip = commit(&source, "wip");

        let err =
            import_sha(&mirror, &source, &wip).expect_err("an import missing c2 must be refused");
        assert!(format!("{err}").contains("incomplete"), "{err}");
        assert!(
            !has_commit(&mirror, &wip).unwrap(),
            "a refused import leaves nothing in the mirror"
        );
        assert_no_quarantine_left(&mirror);
    }

    /// No quarantine survives an import, whatever its outcome: the
    /// quarantine root under the repository's common directory is empty.
    fn assert_no_quarantine_left(mirror: &Path) {
        let common = PathBuf::from(git_output(mirror, &["rev-parse", "--git-common-dir"]).unwrap());
        let root = if common.is_absolute() {
            common
        } else {
            mirror.join(common)
        }
        .join("clone-pool-incoming");
        let left: Vec<_> = std::fs::read_dir(&root)
            .map(|d| d.filter_map(|e| e.ok()).map(|e| e.file_name()).collect())
            .unwrap_or_default();
        assert!(
            left.is_empty(),
            "quarantine left behind in {}: {left:?}",
            root.display()
        );
    }

    /// After an import is refused, the same commit retains cleanly from a
    /// clone that does hold its whole history. A refused import that left
    /// its objects behind would make the commit look already present, and
    /// the retry would then be judged on those leftovers instead of on the
    /// complete clone offered now.
    #[test]
    fn a_refused_import_does_not_block_a_retry_from_a_complete_clone() {
        let tmp = tempfile::TempDir::new().unwrap();
        let work = tmp.path().join("work");
        std::fs::create_dir_all(&work).unwrap();
        run_git(&work, &["init", "-q", "-b", "main"]).unwrap();
        commit(&work, "c1");
        let upstream = tmp.path().join("upstream.git");
        run_git(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--bare",
                work.to_str().unwrap(),
                upstream.to_str().unwrap(),
            ],
        )
        .unwrap();
        let repo_dir = tmp.path().join("pool").join("r");
        ensure_pool_mirror(&repo_dir, upstream.to_str().unwrap(), "main").unwrap();
        let mirror = source_repo(&repo_dir);
        commit(&work, "c2");
        commit(&work, "c3");
        run_git(&work, &["push", "-q", upstream.to_str().unwrap(), "main"]).unwrap();

        // An incomplete source (shallow: c3 only) with a WIP commit on top.
        let shallow = tmp.path().join("shallow");
        run_git(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--depth",
                "1",
                &format!("file://{}", upstream.display()),
                shallow.to_str().unwrap(),
            ],
        )
        .unwrap();
        let wip = commit(&shallow, "wip");
        assert!(
            import_sha(&mirror, &shallow, &wip).is_err(),
            "fixture: import refused"
        );

        // A complete clone that also holds the WIP commit.
        let complete = tmp.path().join("complete");
        run_git(
            tmp.path(),
            &[
                "clone",
                "-q",
                upstream.to_str().unwrap(),
                complete.to_str().unwrap(),
            ],
        )
        .unwrap();
        run_git(&complete, &["fetch", "-q", shallow.to_str().unwrap(), &wip]).unwrap();

        retain_commits(&complete, &repo_dir, "job", &[Sha::new(wip.clone())]).unwrap();
        run_git(&mirror, &["rev-list", "--objects", "--quiet", &wip]).unwrap();
        assert_no_quarantine_left(&mirror);
    }

    /// The alternates value clone-pool builds names the store even when its
    /// path contains `:`, the separator of `GIT_ALTERNATE_OBJECT_DIRECTORIES`:
    /// with it, git sees an object that exists only in that store.
    #[test]
    fn the_alternates_value_survives_a_colon_in_the_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        let repo = tmp.path().join("po:ol").join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        run_git(&repo, &["init", "-q", "-b", "main"]).unwrap();
        let sha = commit(&repo, "c1");
        let empty = tmp.path().join("empty-objects");
        std::fs::create_dir_all(&empty).unwrap();

        let seen = Command::new("git")
            .args(["cat-file", "-e", &sha])
            .current_dir(&repo)
            .env("GIT_OBJECT_DIRECTORY", &empty)
            .env(
                "GIT_ALTERNATE_OBJECT_DIRECTORIES",
                alternates_value(&repo.join(".git").join("objects")).unwrap(),
            )
            .status()
            .unwrap();
        assert!(seen.success(), "the store behind a `:` path is visible");
    }

    /// A fetch into a linked worktree lands in the store the worktree
    /// shares with its main repo. Clones may be worktrees (`adopt` accepts
    /// a `.git` file), and a worktree's own git directory holds no object
    /// store of its own.
    #[test]
    fn a_quarantined_fetch_into_a_linked_worktree_lands_in_the_shared_store() {
        let tmp = tempfile::TempDir::new().unwrap();
        let origin = tmp.path().join("origin");
        std::fs::create_dir_all(&origin).unwrap();
        run_git(&origin, &["init", "-q", "-b", "main"]).unwrap();
        commit(&origin, "c1");
        let main = tmp.path().join("main");
        run_git(
            tmp.path(),
            &[
                "clone",
                "-q",
                origin.to_str().unwrap(),
                main.to_str().unwrap(),
            ],
        )
        .unwrap();
        let wt = tmp.path().join("wt");
        run_git(
            &main,
            &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
        )
        .unwrap();
        let new = commit(&origin, "c2");

        fetch_sha_into(&wt, origin.to_str().unwrap(), &new).unwrap();

        assert!(
            has_commit(&wt, &new).unwrap(),
            "the worktree sees the fetched commit"
        );
        assert!(
            has_commit(&main, &new).unwrap(),
            "it is in the shared store"
        );
    }

    /// The sweep leaves a quarantine alone while its owner is alive — the
    /// lock is held from the moment `owner.lock` exists — and removes it
    /// once the owner is gone.
    #[test]
    fn the_sweep_spares_a_live_quarantine_and_reclaims_a_dead_one() {
        let tmp = tempfile::TempDir::new().unwrap();
        let root = tmp.path().join("clone-pool-incoming");
        std::fs::create_dir_all(&root).unwrap();
        let live = Quarantine::create(&root).unwrap();
        let dir = live.dir.clone();

        sweep_stale_quarantines(&root);
        assert!(dir.exists(), "a live quarantine survives the sweep");

        // A dead owner: its handle closes without the directory going.
        let (kept, owner) = live.into_parts();
        drop(owner);
        sweep_stale_quarantines(&root);
        assert!(!kept.exists(), "a dead owner's quarantine is swept");
    }
}
