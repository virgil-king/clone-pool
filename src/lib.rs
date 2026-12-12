//! Reusable git clone pool: allocate clones at a base commit, do work,
//! release them back for reuse.
//!
//! The public API is three opaque handle types:
//!
//! - [`Pool`] — the pool's root directory; enumerates and groups repos.
//! - [`RepoPool`] — a single named repo's pool (its mirror, recycled
//!   slots, anchor, allocation records). Init, allocate, retain,
//!   reclaim, clean.
//! - [`AllocatedClone`] — a live allocation. Path access, head/resolve,
//!   cleanliness probes (`is_clean`, `has_uncommitted_changes`, and a
//!   structured `status` snapshot), reset, reuse at another commit,
//!   discard, stage a retained commit, fetch from any remote/URL,
//!   release.
//!
//! The design — how objects enter the mirror, retention and the merge
//! ledger, bound upstreams, locking and garbage collection — is described
//! in `docs/design.md`.
//!
//! Construction is cheap (no filesystem I/O). On-disk state appears lazily as you
//! call methods. The pool is commit-addressed: allocation takes a base
//! commit SHA, and the anchor mechanism rejects clones released to the
//! wrong pool.
//!
//! Internal directory layout, lock semantics, and crash-recovery records
//! are implementation details — callers go through the handle types and
//! never touch paths directly.
//!
//! Git subprocesses ignore inherited repository, worktree, index and
//! object store overrides. Callers can use the pool from a Git hook
//! without first clearing the hook's repository environment.
//!
//! ## Locking
//!
//! Two advisory file locks, which never nest: the **pool lock** (`lock`)
//! serializes moving clone directories in and out of the recycled slots,
//! and the **retain lock** (`retained.lock`) serializes writing retained
//! refs with dropping a namespace. Ref writes themselves go through git's
//! own transactions. `docs/design.md` ("Concurrency") lists what each lock
//! covers and why.
//!
//! ## Session ownership
//!
//! [`RepoPool::allocate_for_session`], [`AllocatedClone::release_for_session`], and [`list_ownership`]
//! durably track which clones a caller-supplied session id has acquired
//! but not yet released, independently of process liveness; see
//! `docs/design.md` ("Session ownership").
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
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

mod git_env;
use git_env::git_command;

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
/// from. Being non-shallow, every commit in it carries its full history.
///
/// Always absolute: the mirror is handed to git commands that run in other
/// directories (a clone fetching from it, a quarantine), where a relative
/// path would name somewhere else.
fn mirror_dir(repo_dir: &Path) -> PathBuf {
    absolute_root(repo_dir).join("pool.git")
}

/// The pool's object store: the non-shallow bare mirror at
/// `<repo_dir>/pool.git/`. Fresh slots clone from it, `origin` resolves
/// against it, and the retained-WIP and merged
/// ledger refs live in it.
fn source_repo(repo_dir: &Path) -> PathBuf {
    mirror_dir(repo_dir)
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
/// [`retain_borrowed`] and [`drop_retained_refs`]. A drop reads a
/// namespace's refs and then deletes what it read, and git's per-ref transactions keep
/// each write atomic but cannot order a ref added between the read and the
/// write. The merged ledger ([`record_merged`]) does not take it: ledger
/// entries are named by their own sha, written once and never dropped, so
/// no namespace operation can observe or remove them.
///
/// Deliberately distinct from [`lock_path`]: retain operations run
/// *without* the pool lock so they can overlap [`allocate_from`]'s lock-free
/// finishing phase. The two are never held together (see [`PoolLock`]).
fn retain_lock_path(repo_dir: &Path) -> PathBuf {
    repo_dir.join("retained.lock")
}

/// RAII exclusive `flock(2)` lock on a single lock file.
///
/// The pool variant ([`PoolLock::acquire`]) is taken by [`allocate_from`],
/// [`release_locked`], and [`clean_clones`] to serialize their scan-and-rename
/// work; the retain variant ([`PoolLock::acquire_retain`]) serializes
/// operations on retain namespaces. They lock different files, and no code
/// holds one while taking the other, so the pair cannot deadlock. Advisory
/// locking — same-host only, not NFS-safe. Drop releases it with an
/// explicit `LOCK_UN` (see the `Drop` impl for why closing the file is not
/// enough). A process that dies while holding it releases it too, because
/// the kernel closes its descriptors.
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

    /// Lock a stable sibling of the replaceable index. When nested,
    /// always acquire the pool lock first.
    fn acquire_session(state_file: &Path) -> io::Result<Self> {
        debug!(
            target: "clone_pool::lock",
            state_file = %state_file.display(),
            "PoolLock: acquiring session flock"
        );
        if let Some(parent) = state_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let lock = Self::acquire_file(&state_file.with_extension("lock"), "session")?;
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
}

impl Drop for PoolLock {
    /// Unlock explicitly instead of relying on the close. A `flock` lock
    /// belongs to the open file description, not to one descriptor. A
    /// `git` child that another thread forks while this handle is open
    /// gets a copy of the descriptor and keeps it until it execs, so
    /// closing only our copy would leave the lock held through that
    /// window. `LOCK_UN` releases it for every copy at once.
    fn drop(&mut self) {
        // SAFETY: `self.file` owns the fd for the call's duration.
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}

/// True iff a git working tree has zero modifications (tracked or untracked).
fn is_clean(dir: &Path) -> io::Result<bool> {
    let output = git_command()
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
        git_command().args(args).current_dir(dir),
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
        git_command().args(args).current_dir(dir),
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
        git_command().args(["ls-remote", upstream_url, &refname]),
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
        git_command().args(["ls-remote", "--symref", upstream_url, "HEAD"]),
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
/// - Nothing else writing into the store. The mirror has no working tree,
///   and every clone has an object store of its own.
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
            git_command()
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
    let status = git_command()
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
    let output = git_command()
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
    let mut cmd = git_command();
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
    match ls_remote_lookup(dir, refspec, Source::Origin).map_err(could_not_ask)? {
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
    match deepen_template_from_origin_refs(dir, Source::Origin).map_err(could_not_ask)? {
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
        git_command().args(["clone"]).arg(source).arg(dest),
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
    let out = git_command().args(["init", "--bare"]).arg(dest).output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "git init --bare {:?} failed: {}",
            dest,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// The `receive.hideRefs` value that makes the mirror refuse ref updates:
/// it hides every ref under `refs/` from `git receive-pack`, which rejects
/// an update to a hidden ref.
const HIDE_ALL_REFS: &str = "refs";

/// The `receive.maxInputSize` that makes the mirror refuse pushed objects:
/// receive-pack aborts the unpack of any pack larger than one byte, before
/// its own quarantine is migrated into the object store. Hidden refs alone
/// do not stop that migration on git before 2.36.
const MAX_PUSH_INPUT: &str = "1";

/// Make the mirror refuse every push, so a `git push` run in a clone —
/// whose `origin` is the mirror — fails instead of writing objects that skip
/// the quarantine or moving a branch label or `HEAD`. clone-pool itself only
/// fetches into the mirror and never pushes to it, so nothing of its own is
/// refused. `docs/design.md` ("Present means complete") says why this is
/// config rather than a `pre-receive` hook.
///
/// Idempotent: each setting is written only when the mirror's local config
/// lacks it, so a mirror built without them gets them on the next call.
/// Callers hold the pool lock, so two writers never race on the config
/// file's lock.
fn refuse_pushes(mirror: &Path) -> io::Result<()> {
    // Multi-valued, and git takes the last entry that matches a ref, so
    // `refs` hides everything only as the last entry; `--add` appends it.
    if local_config_values(mirror, "receive.hideRefs")?.last() != Some(&HIDE_ALL_REFS.to_string()) {
        run_git(
            mirror,
            &[
                "config",
                "--local",
                "--add",
                "receive.hideRefs",
                HIDE_ALL_REFS,
            ],
        )?;
    }
    // Single-valued: the last entry is the one git uses.
    if local_config_values(mirror, "receive.maxInputSize")?.last()
        != Some(&MAX_PUSH_INPUT.to_string())
    {
        run_git(
            mirror,
            &[
                "config",
                "--local",
                "--replace-all",
                "receive.maxInputSize",
                MAX_PUSH_INPUT,
            ],
        )?;
    }
    Ok(())
}

/// Every value `key` has in `repo`'s own config file, in order; empty when
/// the key is unset.
fn local_config_values(repo: &Path, key: &str) -> io::Result<Vec<String>> {
    let out = git_command()
        .current_dir(repo)
        .args(["config", "--local", "--get-all", key])
        .output()
        .map_err(|e| io::Error::new(e.kind(), format!("git config in {}: {e}", repo.display())))?;
    // Exit 1 means the key is unset; anything else non-zero is an error.
    if !out.status.success() && out.status.code() != Some(1) {
        return Err(io::Error::other(format!(
            "git config --get-all {key} in {} failed: {}",
            repo.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect())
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
    // The mirror is non-shallow by design (every commit a slot is cloned
    // at must carry its full history), so the tip is fetched at full depth.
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
/// `gc.auto=0` and `maintenance.auto=false` (so no automatic repack or
/// maintenance rewrites files fresh clones are hard-linking), the push
/// refusal ([`refuse_pushes`]), an `origin`
/// remote, a **non-shallow** fetch of
/// `branch`, and the branch landed as both `refs/remotes/origin/<branch>`
/// (the tracking ref the pool keeps present-but-not-current) and
/// `refs/heads/<branch>` + `HEAD` (so a local `git clone` of this bare
/// mirror copies the objects and checks out the tip). `dest` must not
/// already exist.
fn build_mirror(dest: &Path, source_url: &str, branch: &str) -> Result<(), CloneError> {
    git_init_bare(dest)?;
    // Disable auto-gc up front — before any object lands — so the mirror is
    // never repacked out from under a borrowing slot.
    run_git(dest, &["config", "gc.auto", "0"])?;
    // Nor any other automatic maintenance: it writes working files inside
    // the object store, which fresh clones copy with hardlinks while other
    // work runs, and a file appearing or changing mid-copy fails the clone.
    run_git(dest, &["config", "maintenance.auto", "false"])?;
    // Refuse pushes from clones before any clone can exist.
    refuse_pushes(dest)?;
    run_git(dest, &["remote", "add", "origin", source_url])?;
    // Non-shallow fetch: lands the objects + `refs/remotes/origin/<branch>`
    // via origin's default tracking refspec; the tip is read from that ref,
    // never from `FETCH_HEAD`, which is not written: no fetch into the
    // mirror leaves one.
    let mut fetch = PACK_ONLY.to_vec();
    fetch.extend([
        "fetch",
        "--no-tags",
        "--no-write-fetch-head",
        "origin",
        branch,
    ]);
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
/// behind. Local and cheap, so `init` runs it before anything touches the
/// network.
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
/// pool's template must contain. Used by [`release_locked`] to detect a clone that
/// was misrouted to the wrong pool. Returns `None` if no anchor file exists.
///
/// Crate-private: the anchor is internal pool state managed by
/// [`allocate_from`] and [`release_locked`], both of which hold the pool lock.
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

/// Outcome of the lock-protected claim phase of [`allocate_from`]. Tells the
/// (lock-free) finishing phase which slow path it owes.
enum AllocationClaim {
    /// A recycled slot was found, renamed into `dest`, and is ready for
    /// the fetch-and-reset finishing pass ([`prepare_clone`]).
    RecycledSlot,
    /// No recycled slot was available; the allocation record reserves
    /// `dest` and the finishing phase must produce a clone there from
    /// scratch (a clone of the mirror).
    FreshClone,
}

/// Allocate a clone that contains `base_commit`, checked out to that commit.
///
/// Tries recycled clones first. If a recycled clone doesn't have the commit,
/// fetches it from the mirror (local, fast). Falls back to a fresh clone of
/// the mirror if no recycled slots exist.
///
/// # Lock scope
///
/// The per-repo exclusive `flock` is held only for the **claim phase**:
///
/// 1. Anchor read; on first allocate ever, anchor write.
/// 2. Allocation-record write (reserves `dest` against crash-recovery
///    and the parallel [`reclaim_in`] walker).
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
///   outside the pool's slot namespace, which [`reserve_destination`]
///   created empty under the lock and the allocation record reserves; no
///   other allocator touches it.
/// - Retained refs in the mirror are written under the *separate* retain
///   lock ([`retain_commits`]), not the pool lock, so reading them with or
///   without the pool lock has the same semantics. The read here
///   (`has_commit` + a local fetch from the mirror) is safe to run
///   concurrently with a retain write: git's object database tolerates
///   concurrent readers and writers, and a missed in-flight object only
///   sends this allocate down the slower fresh-clone path.
/// - `reclaim_in` (which holds the same lock) walks records atomically
///   with respect to the claim phase and sees a self-consistent record
///   set. Its caller asserts that nothing in its scope is in use; if an
///   allocation is still finishing there regardless, its final mark,
///   which retakes the lock, finds the record gone and fails.
///
/// # Crash safety
///
/// The allocation record is written *before* materialization, naming
/// `dest` as the destination this process owns and marked unfinished; it
/// is marked finished only after materialization succeeds. If the process
/// dies anywhere in between, [`RepoPool::adopt`] refuses `dest`, and a
/// later [`RepoPool::discard`], or a [`reclaim_in`] pass over it,
/// force-removes `dest` if it exists and drops the record.
///
/// On a fatal materialization error returned from this call, the partial
/// `dest` is cleaned up and the record is removed before returning (or a
/// recycled slot put back into `clones/`). That cleanup retakes the pool
/// lock and acts only while the record still carries this allocation's
/// token: `dest` is this call's own from [`reserve_destination`] on, unless
/// someone gave the path up with [`RepoPool::discard`] meanwhile and another
/// allocation took it, in which case both are left to that allocation.
///
/// `upstream` is the handle's binding ([`RepoPool::with_upstream`]): a bound
/// allocation resolves `base_commit` against that source; `None` resolves
/// against the mirror's `origin`.
#[tracing::instrument(
    level = "info",
    name = "allocate",
    skip(repo_dir, dest, base_commit, upstream, session),
    fields(
        repo_dir = %repo_dir.display(),
        dest = %dest.display(),
        base_commit = %base_commit,
        bound = upstream.is_some(),
    )
)]
fn allocate_from(
    repo_dir: &Path,
    dest: &Path,
    base_commit: &str,
    upstream: Option<&str>,
    session: Option<Session<'_>>,
) -> Result<(PathBuf, String), CloneError> {
    let physical = destination(dest)?;
    let dest = physical.as_path();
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
    // Makes sure the mirror refuses pushes, establishes the anchor on
    // first use, reserves `dest` via an allocation record so a crash
    // mid-materialize is recoverable, and either claims a recycled slot
    // (renaming it to `dest`) or decides we'll fresh-clone. The lock is dropped when this block returns —
    // before any slow git work runs.
    // ----------------------------------------------------------------
    debug!(target: "clone_pool::allocate", "allocate: acquiring pool lock");
    let token = allocation_token();
    let claim_result: Result<AllocationClaim, CloneError> = (|| {
        let _lock = PoolLock::acquire(repo_dir)?;
        debug!(
            target: "clone_pool::allocate",
            "allocate: pool lock held; entering claim phase"
        );
        // Whether this call created `dest`; until it has, a failure must
        // leave `dest` and any record for it alone, as they belong to
        // someone else.
        let mut reserved = false;
        let claimed = claim_destination(
            &template,
            repo_dir,
            dest,
            base_commit,
            &token,
            &mut reserved,
            session,
        );
        if let Err(e) = &claimed {
            // Failure during the claim phase (anchor / reservation /
            // record / rename). Once `dest` was reserved, it and its
            // record are this call's own: drop the record best-effort and
            // remove `dest`, which is still the empty directory the
            // reservation made unless the rename landed. Before that,
            // touch nothing: a refused `dest`, or its record, belongs to
            // someone else. Still under the lock, so no other allocator
            // can have reserved `dest` in between.
            warn!(
                target: "clone_pool::allocate",
                error = ?e,
                reserved,
                "allocate: failed in claim phase"
            );
            if reserved && owns_allocation_record(repo_dir, dest, &token).unwrap_or(false) {
                let _ = std::fs::remove_dir_all(dest);
                remove_allocation_record(repo_dir, dest);
            }
        }
        claimed
    })();
    let claim = claim_result?;
    finish_allocate(
        &template,
        repo_dir,
        dest,
        base_commit,
        &token,
        &claim,
        upstream,
    )?;
    Ok((physical, token))
}

/// The claim phase of [`allocate_from`], run under the pool lock: set up the
/// mirror and anchor, reserve `dest` (setting `reserved` once it has), write
/// its record, and claim a recycled slot or settle on a fresh clone.
fn claim_destination(
    template: &Path,
    repo_dir: &Path,
    dest: &Path,
    base_commit: &str,
    token: &str,
    reserved: &mut bool,
    session: Option<Session<'_>>,
) -> Result<AllocationClaim, CloneError> {
    // A mirror built without the push refusal gets it before the clone
    // this call hands out can push.
    refuse_pushes(template)?;
    if read_pool_anchor(repo_dir)?.is_none() {
        // Local-only: the mirror's own HEAD, read under the pool lock,
        // which must never wait on origin.
        let head = canonicalize_commit(template, "HEAD")?;
        write_pool_anchor(repo_dir, &head)?;
    }
    // Reserve the destination first so a crash during materialization
    // leaves a record that `discard` or `reclaim_in` can resolve. The record
    // uses the physical parent and leaf as its key. Reserving refuses a
    // path that a record holds or where anything exists, and
    // creates `dest` empty: from here on, `dest` and its record are this
    // call's own, and the claim-failure cleanup in `allocate_from` removes
    // only those.
    reserve_destination(repo_dir, dest, base_commit, token, session)?;
    *reserved = true;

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
            // Replaces the empty directory `reserve_destination` made.
            let id = DirectoryId::read(&slot_path)?;
            std::fs::rename(&slot_path, dest)?;
            bind_directory(repo_dir, dest, id)?;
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
}

/// The materialize phase of [`allocate_from`], run with no lock held, and
/// the final mark that the allocation finished.
fn finish_allocate(
    template: &Path,
    repo_dir: &Path,
    dest: &Path,
    base_commit: &str,
    token: &str,
    claim: &AllocationClaim,
    upstream: Option<&str>,
) -> Result<(), CloneError> {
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
    let materialize_result = materialize_allocation(
        template,
        repo_dir,
        dest,
        base_commit,
        token,
        claim,
        upstream,
    );
    if let Err(e) = materialize_result {
        warn!(
            target: "clone_pool::allocate",
            error = ?e,
            "allocate: failed in materialization phase"
        );
        remove_failed_allocation(repo_dir, dest, token);
        return Err(e);
    }
    // The record is marked finished last, so a process killed at any
    // earlier point leaves a clone that `adopt` refuses. A failure here
    // cleans nothing up: the record may be gone because a release or
    // reclaim took `dest`, which may by now hold another allocation, and
    // a clone left with its record unfinished is never adopted anyway.
    finish_allocation_record(repo_dir, dest, Some(token))?;
    info!(
        target: "clone_pool::allocate",
        "allocate: materialization complete"
    );
    Ok(())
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
/// own Phase 2 fetch. That is what lets Phase 2 run with no lock held.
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
    if let Some(sha) = ls_remote_lookup(template, input, Source::Origin)? {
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
    // becomes the body of the terminal error, so whoever reads the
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
    let swept = match deepen_template_from_origin_refs(template, Source::Origin) {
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
/// The message is written for whoever has to act on it — often a program
/// or an agent reading a failure reason with no human in the loop. It
/// therefore names the offending input, lists what was already tried so a
/// retry of the same thing is visibly pointless,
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
    let out = git_command()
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

/// Resolve `input` for a handle bound to `upstream` ([`RepoPool::with_upstream`])
/// and make sure `dir`'s object store holds the commit.
///
/// A name — branch, tag, `HEAD`, any advertised ref — is asked of `upstream`
/// only, on every call: a label in `dir`, or another source's ref, never
/// answers for a bound handle. An object id (full or abbreviated) is matched
/// against objects only, never against a ref whose name happens to look like
/// hex ([`commit_by_object_id`]); objects are immutable, so one already in the
/// store, whichever source brought it, is the commit the id names. A missing
/// commit is fetched by id from `upstream`, and an abbreviation by sweeping
/// the history behind `upstream`'s branches and tags. Every fetch goes through
/// the quarantine ([`quarantined_fetch`]), so the store's completeness holds
/// for bound sources too, and none writes a ref or `FETCH_HEAD`.
///
/// An `upstream` that cannot be asked is a retryable error, never a miss.
fn resolve_bound(dir: &Path, input: &str, upstream: &str) -> Result<String, CloneError> {
    let source = Source::Url(upstream);
    let could_not_ask = |e: io::Error| {
        CloneError::Other(io::Error::new(
            e.kind(),
            format!(
                "cannot resolve {input:?} against {upstream}: the source could not be \
                 asked, so the name's absence is not established (retryable): {e}"
            ),
        ))
    };
    if let Some(oid) = ls_remote_lookup(dir, input, source).map_err(could_not_ask)? {
        if !has_commit(dir, &oid)? {
            fetch_sha_into(dir, upstream, &oid).map_err(could_not_ask)?;
        }
        return canonicalize_commit(dir, &oid).map_err(CloneError::from);
    }
    if is_full_object_id(input) || is_abbreviated_object_id(input) {
        if let Some(sha) = commit_by_object_id(dir, input)? {
            return Ok(sha);
        }
        if is_full_object_id(input) && fetch_sha_into(dir, upstream, input).is_ok() {
            if let Some(sha) = commit_by_object_id(dir, input)? {
                return Ok(sha);
            }
        }
        deepen_template_from_origin_refs(dir, source).map_err(could_not_ask)?;
        if let Some(sha) = commit_by_object_id(dir, input)? {
            return Ok(sha);
        }
    }
    Err(CloneError::UnresolvableRef {
        refspec: input.to_owned(),
        details: format!(
            "{input:?} names no branch, tag or commit of {upstream}: asked it for an \
             advertised ref of that name, and looked for the commit by id. Supply a \
             branch or tag {upstream} advertises, or a commit id it serves."
        ),
    })
}

/// Whether `input` is the complete object id of a commit `dir` holds,
/// asked of the object store alone, so neither a prefix nor a ref named like
/// an id qualifies. Ids compare without regard to case, as git reads them.
fn held_full_id(dir: &Path, input: &str) -> io::Result<bool> {
    Ok(commit_by_object_id(dir, input)?.is_some_and(|sha| sha.eq_ignore_ascii_case(input)))
}

/// The commit `input` names as an object id (full or abbreviated), matched
/// against `dir`'s objects only. `rev-parse --verify` would also accept a ref
/// whose name looks like hex, so the id is first disambiguated in the object
/// store. `Ok(None)` when no object, or more than one, matches, or the match
/// is not a commit.
fn commit_by_object_id(dir: &Path, input: &str) -> io::Result<Option<String>> {
    let matches = git_output(dir, &["rev-parse", &format!("--disambiguate={input}")])?;
    let mut matches = matches.lines();
    let (Some(sha), None) = (matches.next(), matches.next()) else {
        return Ok(None);
    };
    Ok((git_output(dir, &["cat-file", "-t", sha])? == "commit").then(|| sha.to_owned()))
}

/// [`allocate_from`] for an unbound handle. Test shorthand.
#[cfg(test)]
fn allocate(repo_dir: &Path, dest: &Path, base_commit: impl AsRef<str>) -> Result<(), CloneError> {
    allocate_from(repo_dir, dest, base_commit.as_ref(), None, None).map(drop)
}

/// Resolve an allocation's `input` the way its handle resolves names:
/// against the bound upstream ([`resolve_bound`]) or against `origin`
/// ([`resolve_input_to_sha`]).
fn resolve_for_allocation(
    template: &Path,
    input: &str,
    upstream: Option<&str>,
) -> Result<String, CloneError> {
    match upstream {
        Some(upstream) => resolve_bound(template, input, upstream),
        None => resolve_input_to_sha(template, input),
    }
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
fn is_local_sha_input(repo_dir: &Path, input: &str, upstream: Option<&str>) -> io::Result<bool> {
    let full = is_full_object_id(input);
    // A bound handle takes only the full id of a commit the mirror holds,
    // asked of the object store: a prefix, or a name merely shaped like an
    // id of another hash length, could match a ref in the mirror, which
    // never answers for a bound source. Everything else goes to
    // [`resolve_bound`].
    if upstream.is_some() {
        return held_full_id(&source_repo(repo_dir), input);
    }
    if !full && !is_abbreviated_object_id(input) {
        return Ok(false);
    }
    let mirror = source_repo(repo_dir);
    if resolves_as_ref(&mirror, input)? {
        return Ok(false);
    }
    if !full && ls_remote_lookup(&mirror, input, Source::Origin)?.is_some() {
        return Ok(false);
    }
    Ok(true)
}

/// Collapse a multi-line git error into one line for embedding in an
/// error message.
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
fn deepen_template_from_origin_refs(template: &Path, source: Source) -> io::Result<usize> {
    let refs = ls_remote_all_refs(template, source)?;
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
        let mut args: Vec<&str> = vec!["--no-tags", "--no-write-fetch-head", source.arg()];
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
fn ls_remote_all_refs(template: &Path, source: Source) -> io::Result<Vec<(String, String)>> {
    if matches!(source, Source::Origin) && !origin_configured(template)? {
        return Ok(Vec::new());
    }
    let stdout = git_output(
        template,
        &["ls-remote", "--refs", "--heads", "--tags", source.arg()],
    )?;
    Ok(stdout.lines().filter_map(parse_ls_remote_line).collect())
}

/// Where a pool operation asks about names and fetches history from: the
/// mirror's own `origin`, or a source a handle is bound to
/// ([`RepoPool::with_upstream`]). A bound source is passed to git as a URL
/// or path on the command line, so it never changes the mirror's
/// configuration or remote-tracking refs.
#[derive(Clone, Copy, Debug)]
enum Source<'a> {
    Origin,
    Url(&'a str),
}

impl<'a> Source<'a> {
    /// The argument git takes for this source: the remote name or the URL.
    fn arg(self) -> &'a str {
        match self {
            Source::Origin => "origin",
            Source::Url(url) => url,
        }
    }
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
fn ls_remote_lookup(template: &Path, input: &str, source: Source) -> io::Result<Option<String>> {
    // `ls-remote`'s patterns match the *tail* of a refname, so `foo` also
    // lists `refs/heads/team/foo` and `refs/pull/1/foo`. Ask once for
    // `<input>` and `<input>^{}` (the peeled line of an annotated tag), then
    // keep only a line whose name is exactly one this input can name.
    let deref_pattern = format!("{input}^{{}}");
    let (status, stdout) = run_ls_remote(template, &[input, &deref_pattern], source)?;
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
    let out = git_command()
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
fn run_ls_remote(
    template: &Path,
    patterns: &[&str],
    source: Source,
) -> io::Result<(LsRemoteStatus, String)> {
    // Probe origin config first. Exit code is git's API for this query;
    // no stderr inspection. If origin is not configured (local-only
    // templates, exotic setups), short-circuit to `NoOrigin` so the
    // resolver can still serve commits already present in the template
    // ODB.
    // A bound source is always configured: it is the URL itself.
    if matches!(source, Source::Origin) && !origin_configured(template)? {
        return Ok((LsRemoteStatus::NoOrigin, String::new()));
    }

    let mut args: Vec<&str> = vec!["ls-remote", "--exit-code", source.arg()];
    args.extend_from_slice(patterns);
    let start = std::time::Instant::now();
    let output = git_command().args(&args).current_dir(template).output()?;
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
                "git ls-remote --exit-code {} {patterns:?} in {} failed: {}",
                source.arg(),
                template.display(),
                stderr.trim()
            )))
        }
        None => Err(io::Error::other(format!(
            "git ls-remote --exit-code {} {patterns:?} in {} terminated by signal",
            source.arg(),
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

/// Bring every ref retained under `namespace` (nested namespaces included)
/// from the mirror into the clone at `dest`, under the same ref names, and
/// return how many such refs the clone then holds.
///
/// One `fetch --prune` with a glob refspec over the namespace's ref prefix
/// ([`refname::wip_prefix`]): commits retained since an earlier call arrive,
/// and refs dropped since go. The encoded prefix ends in `,/`, so a sibling
/// namespace that only shares a name prefix (`proj2` beside `proj`) is never
/// matched. The fetch writes no `FETCH_HEAD`, does not recurse into
/// submodules, and lands objects in the clone only — the mirror is read,
/// never written. The refs live under `refs/retained/**`, which [`sanitize_clone`]
/// and [`reuse_at`] strip, so they never reach the clone's next user or
/// outlive the commit it is moved off. It takes no lock: a retain or drop
/// running at the same moment may be only partly visible, and the next call
/// catches up.
fn stage_retained_namespace(repo_dir: &Path, dest: &Path, namespace: &str) -> io::Result<usize> {
    let prefix = refname::wip_prefix(namespace)?;
    let mirror = source_repo(repo_dir);
    if !mirror.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("the pool's mirror {} does not exist", mirror.display()),
        ));
    }
    let mirror_str = mirror
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 mirror path"))?;
    let refspec = format!("+{prefix}*:{prefix}*");
    run_git(
        dest,
        &[
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--recurse-submodules=no",
            "--prune",
            mirror_str,
            &refspec,
        ],
    )?;
    let listed = git_output(dest, &["for-each-ref", "--format=%(refname)", &prefix])?;
    Ok(listed.lines().filter(|line| !line.is_empty()).count())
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

/// Lock-free finishing pass for [`allocate_from`]. Performs whichever git
/// work the claim phase ([`AllocationClaim`]) deferred:
///
/// - [`AllocationClaim::RecycledSlot`]: `dest` already holds a renamed
///   slot. If `base_commit` is a commit id the mirror already holds (a
///   retained commit, say), fetch it from the mirror into `dest` and
///   reset. Otherwise resolve `base_commit` ([`resolve_for_allocation`]:
///   against origin, or against the bound source when `upstream` is set),
///   which lands its objects in the mirror as needed, then
///   [`prepare_clone`] fetches from the mirror, resets, and cleans.
/// - [`AllocationClaim::FreshClone`]: `dest` is empty; clone fresh from
///   the mirror, then reset to the commit, resolved the same way.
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
    // `upstream` stays out of the span: a source URL may carry credentials.
    skip(template, repo_dir, dest, base_commit, claim, upstream),
    fields(dest = %dest.display(), bound = upstream.is_some())
)]
fn materialize_allocation(
    template: &Path,
    repo_dir: &Path,
    dest: &Path,
    base_commit: &str,
    token: &str,
    claim: &AllocationClaim,
    upstream: Option<&str>,
) -> Result<(), CloneError> {
    // Resolution may contact a remote. Check again before writing to the
    // destination, even when the claim was valid before resolution.
    let validate = || validate_allocation(repo_dir, dest, token);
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
                let retain_probe = match is_local_sha_input(repo_dir, base_commit, upstream) {
                    Ok(true) => {
                        validate()?;
                        try_fetch_retain_only_commit_into(repo_dir, dest, base_commit)
                    }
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
                        validate()?;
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
                let resolved = resolve_for_allocation(template, base_commit, upstream)?;
                debug!(
                    target: "clone_pool::materialize",
                    resolved_sha = %resolved,
                    "materialize: prepare_clone"
                );
                validate()?;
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
                    // A path discarded and allocated again meanwhile holds
                    // another allocation's clone, which stays where it is.
                    match owns_allocation_record(repo_dir, dest, token) {
                        Ok(true) => {}
                        Ok(false) => {
                            return Err(format!(
                                "; the slot was not restored: {} was discarded \
                                 meanwhile, and may hold another allocation",
                                dest.display()
                            ));
                        }
                        Err(read_err) => {
                            return Err(format!(
                                "; additionally failed to read the allocation record: {read_err}"
                            ));
                        }
                    }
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
            // case of work retained before its clone was released: the WIP
            // commit lives only among the retained refs, not in any slot. Without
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
            let local_sha = match is_local_sha_input(repo_dir, base_commit, upstream) {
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
                validate()?;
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
                validate()?;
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
            let resolved = resolve_for_allocation(template, base_commit, upstream)?;
            validate()?;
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
            validate()?;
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
/// Paths are relative to the clone root and preserve the filename
/// bytes reported by Git. Renames and copies record only the destination.
/// Git omits ignored entries (`!!`) because we do not pass `--ignored`.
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

/// Read a NUL-delimited snapshot so Git emits unquoted paths.
fn status(dir: &Path) -> io::Result<Status> {
    let output = git_command()
        .args(["status", "--porcelain=v1", "-z"])
        .current_dir(dir)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git status in {} failed: {}",
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(parse_status_porcelain(&output.stdout))
}

/// Parse `git status --porcelain=v1 -z` into the buckets on [`Status`].
fn parse_status_porcelain(stdout: &[u8]) -> Status {
    use std::os::unix::ffi::OsStrExt;

    let mut out = Status::default();
    let mut fields = stdout.split(|&byte| byte == 0);
    while let Some(field) = fields.next() {
        let &[x, y, b' ', ref name @ ..] = field else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        // With -z, the destination comes first, followed by a separate source.
        if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            fields.next();
        }
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(name));
        // Untracked is exclusively `??` and never co-occurs with other
        // statuses — short-circuit so we don't double-bucket it as
        // staged-`?` or worktree-`?`.
        if x == b'?' && y == b'?' {
            out.untracked.push(path);
            continue;
        }
        // Index column: anything other than space (or `?`, handled
        // above) means the index differs from HEAD.
        if x != b' ' && x != b'?' {
            out.staged.push(path.clone());
        }
        // Worktree column: 'M' is modification, 'D' is deletion. Other
        // worktree codes (e.g. 'U' unmerged) don't fit the documented
        // buckets and are left to a future expansion.
        if y == b'M' {
            out.modified.push(path.clone());
        }
        if y == b'D' || x == b'D' {
            out.deleted.push(path);
        }
    }
    out
}

/// Check if a git working tree has uncommitted changes to tracked files.
/// Unlike `is_clean`, this ignores untracked files.
fn has_uncommitted_changes(dir: &Path) -> io::Result<bool> {
    // -uno excludes untracked files from the output
    let output = git_command()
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
/// Called before recycling a clone or reusing it in place,
/// so retained refs from one job never leak into the next allocator that
/// claims the slot. The mirror is the authoritative store for retained
/// commits — clones should never carry `refs/retained/**` of their own
/// once they're back in the pool.
///
/// Listing uses `for-each-ref --format=%(refname) refs/retained` and each
/// match is deleted with `update-ref -d`. A clone with no such refs is a
/// no-op (the for-each-ref output is empty). Caller must hold the pool
/// lock. A listing or deletion error stops cleanup.
fn strip_retained_refs(clone_dir: &Path) -> io::Result<()> {
    for refname in list_refs(clone_dir, "%(refname)", "refs/retained")? {
        run_git(clone_dir, &["update-ref", "-d", &refname])?;
    }
    Ok(())
}

#[cfg(test)]
fn release(clone_dir: &Path, repo_dir: &Path) -> io::Result<()> {
    release_locked(clone_dir, repo_dir, &PoolLock::acquire(repo_dir)?, false)
}

/// Release a repo clone back to the pool for reuse.
///
/// Unless explicitly discarded, tracked changes block release. Untracked
/// files are cleaned up automatically. On success, resets and moves to a
/// free slot inside `<repo_dir>/clones/`.
///
/// Ordering contract (all under one pool-lock acquisition):
/// 1. anchor check — reject misrouted clones before touching them
/// 2. reject tracked changes unless the caller requested their removal
/// 3. sanitize — reset, clean and strip clone-local retained refs
/// 4. rename into the next free slot
/// 5. drop the allocation record
///
/// The anchor check must be under the lock to close a TOCTOU against a
/// concurrent [`allocate_from`] that may be writing the anchor for a brand-new
/// pool. Lock-hold is bounded by the cost of `git clean -fd`, which
/// scales with the *untracked* footprint of the clone (build artifacts,
/// generated files) — not by tracked-file changes. For pools backed by
/// repos with large build trees this can be seconds, not milliseconds.
fn release_locked(
    clone_dir: &Path,
    repo_dir: &Path,
    _lock: &PoolLock,
    discard_edits: bool,
) -> io::Result<()> {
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
    if !discard_edits && has_uncommitted_changes(clone_dir)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "clone at {} has uncommitted changes, cannot release",
                clone_dir.display()
            ),
        ));
    }
    sanitize_clone(clone_dir)?;
    move_to_slot(clone_dir, repo_dir)?;
    // Best-effort: drop the allocation record now that the clone is
    // back in the recycled pool. We do this while still holding the
    // lock so `reclaim_in` never sees a phantom entry.
    remove_allocation_record(repo_dir, clone_dir);
    Ok(())
}

/// Under the pool lock, remove job state while keeping ignored build caches.
/// Only a fully sanitized clone may be moved into a recycled slot.
fn sanitize_clone(clone_dir: &Path) -> io::Result<()> {
    run_git(clone_dir, &["reset", "--hard", "HEAD"])?;
    run_git(clone_dir, &["clean", "-fd"])?;
    strip_retained_refs(clone_dir)
}

/// Move a sanitized clone under the pool lock. A move failure leaves the
/// allocation in place for retry, even during reclaim.
fn move_to_slot(clone_dir: &Path, repo_dir: &Path) -> io::Result<()> {
    let cd = clones_dir(repo_dir);
    std::fs::create_dir_all(&cd)?;
    let slot = next_slot_index(&cd)?;
    std::fs::rename(clone_dir, cd.join(slot.to_string()))
}

/// Re-base a live clone onto `new_commit` in place, without releasing
/// it back to the pool and re-allocating.
///
/// This is the fast path for the "release then immediately re-acquire
/// at a different commit" pattern (high-churn callers like build
/// sandboxes): it holds the pool lock once and never renames the
/// directory through a recycled slot, where release + allocate would
/// take the lock twice and round-trip the clone in and out of
/// `clones/`. The clone keeps its path and its allocation record — the
/// caller's handle remains usable, now pointing at `new_commit`. The
/// record is marked unfinished while the clone moves, so a clone whose
/// `reuse_at` was cut short cannot be adopted as if it were at either
/// commit.
///
/// **Destructive.** Like [`reset_to`], this discards all uncommitted
/// work and any commits not reachable from `new_commit`. Callers that
/// need to preserve WIP must [`retain_commits`] first (exactly as they
/// would before [`release_locked`]).
///
/// Lock scoping mirrors [`allocate_from`]: the pool lock guards only the
/// brief check against shared pool state, and the slow git work runs
/// lock-free so concurrent pool operations are not stalled by a slow
/// upstream.
///
/// 1. Lock held — anchor check: reject a clone misrouted from another
///    pool. The anchor is shared pool state, so the read is serialized
///    against a concurrent [`allocate_from`] that may be writing it for a
///    brand-new pool.
/// 2. Lock-free — materialize at `new_commit`:
///    - fetch `new_commit` if absent: from the template, then the retain
///      repo (which may hold a WIP commit after a yield), mirroring
///      [`materialize_allocation`].
///    - mark the allocation record unfinished, naming `new_commit`
///      (briefly taking the lock). The fetches move no ref, so a clone
///      whose fetch failed is still at the commit its record names.
///    - `reset_to(new_commit)`: detach, hard reset, clean.
///    - strip `refs/retained/**` so the reused clone starts as clean a
///      slate as a fresh allocation.
/// 3. Lock held, briefly — mark the record finished.
///
/// An error leaves the record unfinished; calling `reuse_at` again
/// finishes it.
///
/// Phase 2 touches only the live clone's own working tree and object
/// store; the template and retain repo are read as remotes (fetched
/// from, never written), exactly as [`allocate_from`]'s lock-free finishing
/// phase does. The clone already holds a live allocation record and is
/// never visible to a concurrent [`allocate_from`]'s slot scan, so no shared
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
        if !has_commit(clone_dir, new_commit)? {
            // Fail before the record is marked unfinished: nothing has
            // moved, and the clone is still adoptable where it is.
            if !has_commit(&template, new_commit)? {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "reuse_at: {new_commit} is in neither the clone at {} \
                         nor the pool's mirror",
                        clone_dir.display()
                    ),
                ));
            }
            let full_sha = canonicalize_commit(&template, new_commit)?;
            run_git(clone_dir, &["fetch", "--no-tags", template_str, &full_sha])?;
        }
    }
    // The fetches above move no ref. From here until the record is marked
    // finished again, a process killed part way leaves a clone `adopt`
    // refuses.
    let recorded = unfinish_allocation_record(repo_dir, clone_dir, new_commit)?;
    reset_to(clone_dir, new_commit)?;
    strip_retained_refs(clone_dir)?;
    if let Some(token) = recorded {
        finish_allocation_record(repo_dir, clone_dir, token.as_deref())?;
    }
    Ok(())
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
/// iterations can recover these commits via [`allocate_from`], which checks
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
    // `init` call's `ensure_branch` needs and the `gc.auto=0` the pool
    // relies on; a lazily `git init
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
    // holding the lock across them would stall every one of those. Each
    // fetch is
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

/// Remove all retained refs under the encoded `namespace` from the pool's
/// mirror, in one atomic transaction: every ref goes, or none do.
///
/// Callers drop a namespace when the work it held is finished, so retained
/// refs do not accumulate across jobs; the objects themselves stay until a
/// garbage collection.
///
/// The function is idempotent: if no refs exist for the given namespace (or
/// if the mirror doesn't exist at all), it returns `Ok(())` without error.
fn drop_retained_refs(repo_dir: &Path, namespace: &str) -> io::Result<()> {
    // A caller namespace encodes under `refs/retained/wip/`, so it can
    // never name a ledger entry and needs no reserved-word guard against
    // `refs/retained/merged/**`. An empty or malformed namespace is
    // refused by the encoder.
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
/// never auto-dropped, so a merged sha stays readable long after the
/// job that produced it is gone. (Job WIP namespaces are still dropped at
/// teardown; only `merged/` persists.)
///
/// Idempotent: re-recording an already-ledgered sha is a no-op, so a
/// caller that crashes between merging and recording, and records again
/// on retry, is harmless.
///
/// **Fetch-if-absent.** A merge oid created by a backend the pool
/// never saw — GitHub's merge commit being the motivating case — is not
/// yet in the mirror. When `sha` is absent, this sha-direct fetches it
/// from origin before writing the ref. If it still can't be landed (not
/// reachable upstream, offline), the call fails **loudly** rather than
/// writing a dangling ledger ref a reader would later hit as
/// `bad object`.
fn record_merged(repo_dir: &Path, sha: &str, upstream: Option<&str>) -> Result<(), CloneError> {
    let target = source_repo(repo_dir);

    // The mirror is `RepoPool::init`'s responsibility: it carries the
    // `origin` remote the fetch-if-absent step below needs and the
    // `gc.auto=0` the pool relies on. A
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

    // Fetch-if-absent. Git's object DB tolerates a concurrent retain
    // writer, and the ancestry-free sha-direct fetch can't perturb another
    // caller's refs.
    // Probe with `unwrap_or(false)`: a probe error (e.g. `cat-file -e` on a
    // malformed object name) is treated as "not confirmed present", so we
    // fall through to the fetch attempt rather than propagating a retryable
    // `Other`. The object's real presence is re-confirmed after the fetch,
    // where only a definite absence is terminal.
    if !has_commit(&target, sha).unwrap_or(false) {
        // A bound handle's merges land on its own source.
        let upstream = match upstream {
            Some(upstream) => upstream.to_owned(),
            None => template_origin_url(repo_dir)?,
        };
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
/// A dependent/stacked job building on a base a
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
    /// The process that allocated the clone, for diagnostics only. Nothing
    /// asks whether it is alive: a clone outlives the process that
    /// allocated it whenever another adopts it, so that process's liveness
    /// says nothing about whether the clone is in use.
    pid: u32,
    #[serde(default)]
    owner: Owner,
    dest_path: PathBuf,
    #[serde(default)]
    directory: Option<DirectoryId>,
    allocated_at: u64,
    /// The commit-ish the clone was last asked for: by the allocation, or
    /// by the latest [`reuse_at`].
    base_commit: String,
    /// Whether the allocation, or the latest [`reuse_at`], finished
    /// putting the clone at `base_commit` (the clone's user may have moved
    /// it since). The record is written with `false` before an allocation
    /// or [`reuse_at`] touches the clone, and set to `true` only once it
    /// has finished, so a process killed in between leaves a record that
    /// says so. [`RepoPool::adopt`] refuses
    /// an unfinished clone, and [`RepoPool::discard`] and [`reclaim_in`]
    /// remove one.
    ///
    /// A missing flag defaults to finished. Identity is checked separately.
    #[serde(default = "record_without_finished_flag")]
    finished: bool,
    /// Names the allocation that wrote the record ([`allocation_token`]),
    /// so that its failure cleanup, slot restore and final mark act only
    /// while the record, and so `dest`, are still its own: a path given up
    /// with [`RepoPool::discard`] and allocated again meanwhile carries
    /// another token. A record without one was written by an older binary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    token: Option<String>,
}

fn record_without_finished_flag() -> bool {
    true
}

/// An absent owner field cannot prove that a clone was acquired anonymously.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Owner {
    #[default]
    Unknown,
    Anonymous,
    Session(String),
}

/// Version 3 distinguishes anonymous and session acquisitions.
const ALLOCATION_RECORD_SCHEMA_VERSION: u32 = 3;

#[derive(Debug, Serialize, Deserialize)]
struct AllocationEnvelope {
    schema_version: u32,
    #[serde(flatten)]
    record: AllocationRecord,
}

/// Hash only resolved destinations. A key locates a record, never authorizes it.
fn slot_id_for(dest: &Path) -> String {
    let mut hasher = DefaultHasher::new();
    dest.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Resolve existing components in filesystem order. A missing suffix is
/// safe to append only if it contains ordinary names (no dangling link or
/// unresolved parent traversal).
fn physical_path(path: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let mut prefix = absolute.as_path();
    loop {
        match prefix.canonicalize() {
            Ok(real) if prefix == absolute => return Ok(real),
            Ok(real) => return Ok(real.join(absolute.strip_prefix(prefix).unwrap())),
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    && !dest_exists(prefix)?
                    && prefix.file_name().is_some() =>
            {
                prefix = prefix.parent().unwrap();
            }
            Err(e) => return Err(e),
        }
    }
}

/// Keep the leaf opaque so even a dangling symlink occupies the destination.
fn destination(path: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let name = absolute.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "allocation requires a directory name",
        )
    })?;
    Ok(physical_path(absolute.parent().unwrap())?.join(name))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct DirectoryId {
    device: u64,
    inode: u64,
    created: SystemTime,
}

impl DirectoryId {
    fn read(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = path.symlink_metadata()?;
        if !meta.is_dir() {
            return Err(io::Error::other(format!(
                "expected a directory at {}",
                path.display()
            )));
        }
        // Inodes can be reused immediately after deletion.
        Ok(Self {
            device: meta.dev(),
            inode: meta.ino(),
            created: meta.created()?,
        })
    }
}

impl AllocationRecord {
    /// A missing destination permits record cleanup only. Never infer
    /// ownership of a present directory from its name or Git history.
    fn validate(&self, dest: &Path) -> io::Result<bool> {
        if !self.dest_path.is_absolute()
            || self.dest_path.as_os_str() != dest.as_os_str()
            || destination(dest)?.as_os_str() != dest.as_os_str()
        {
            return Err(io::Error::other(format!(
                "allocation path mismatch at {}",
                dest.display()
            )));
        }
        if !dest_exists(dest)? {
            return Ok(false);
        }
        if self.token.is_none() || self.directory.as_ref() != Some(&DirectoryId::read(dest)?) {
            return Err(io::Error::other(format!(
                "missing or mismatched allocation identity at {}",
                dest.display()
            )));
        }
        Ok(true)
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Path of the allocation record for a clone at `dest`.
fn allocation_record_path(repo_dir: &Path, dest: &Path) -> PathBuf {
    allocated_dir(repo_dir).join(format!("{}.json", slot_id_for(dest)))
}

enum DiscardGuard<'a> {
    Any,
    Anonymous,
    Allocation(&'a str),
    Missing,
}

/// [`RepoPool::discard`]: under the pool lock, remove the verified clone at
/// `clone_dir`, then its allocation record. The record goes last, so a
/// process killed part way leaves at worst a record whose clone is gone,
/// which a second `discard` removes.
fn discard(repo_dir: &Path, clone_dir: &Path, guard: DiscardGuard<'_>) -> io::Result<()> {
    let _lock = PoolLock::acquire(repo_dir)?;
    let record_path = allocation_record_path(repo_dir, clone_dir);
    let record = match read_allocation_record(&record_path) {
        Ok(record) => record,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if !matches!(guard, DiscardGuard::Any) && !dest_exists(clone_dir)? {
                return Ok(());
            }
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "discard: no allocation record for {} in pool {}; it is not a \
                     clone of this pool, so it is left alone",
                    clone_dir.display(),
                    repo_dir.display()
                ),
            ));
        }
        Err(e) => return Err(e),
    };
    match guard {
        DiscardGuard::Any => (),
        DiscardGuard::Allocation(token) if record.token.as_deref() != Some(token) => {
            return Err(io::Error::other("stale allocation"))
        }
        _ if record.owner != Owner::Anonymous => {
            return Err(io::Error::other("expected an anonymous allocation"))
        }
        _ => (),
    }
    if record.validate(clone_dir)? {
        if matches!(guard, DiscardGuard::Missing) {
            return Err(io::Error::other("allocation directory is present"));
        }
        std::fs::remove_dir_all(clone_dir)?;
    }
    std::fs::remove_file(&record_path)
}

/// Claim `dest` for the allocation `token` names, under the pool lock:
/// refuse it if an allocation record reserves it
/// ([`CloneError::DestinationAllocated`]) or if anything exists there
/// ([`CloneError::DestinationExists`]), and otherwise write its unfinished
/// record and create it as an empty directory, making its missing parents
/// first. If identity cannot be persisted, leave the reservation for inspection.
///
/// `create_dir` is the final existence check, so the answer cannot go
/// stale between checking and creating.
///
/// A record reserves the path even when its clone is gone, whoever wrote
/// it: an allocation or [`reuse_at`] may still be running there, or a
/// process that allocated or adopted the clone may still hold a handle
/// whose methods would run git in the new clone — or, while it is still the
/// empty directory made here, in whatever repository encloses it. The pool
/// cannot tell, so the path stays reserved until the caller gives it up
/// with [`RepoPool::discard`] or [`RepoPool::reclaim_in`]. So allocation
/// never replaces a record.
fn reserve_destination(
    repo_dir: &Path,
    dest: &Path,
    base_commit: &str,
    token: &str,
    session: Option<Session<'_>>,
) -> Result<(), CloneError> {
    match read_allocation_record(&allocation_record_path(repo_dir, dest)) {
        Ok(record) if !dest_exists(dest)? => {
            return Err(CloneError::DestinationAllocated {
                path: dest.to_path_buf(),
                pid: record.pid,
            });
        }
        // A record whose clone is still there is refused below, as an
        // existing destination.
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        // A record that cannot be read may belong to a live allocation.
        Err(e) => return Err(e.into()),
    }
    let exists = || CloneError::DestinationExists {
        path: dest.to_path_buf(),
    };
    // Checked before the record is written, so a refusal leaves any record
    // there (a live clone's) as it was.
    if dest_exists(dest)? {
        return Err(exists());
    }
    let parent = dest.parent().unwrap();
    std::fs::create_dir_all(parent)?;
    // Fail before claiming anything on filesystems without birth times.
    DirectoryId::read(parent)?;
    if destination(dest)? != dest {
        return Err(io::Error::other("allocation parent changed during reservation").into());
    }
    // Publish the index first. A reader must take this pool lock before
    // deciding that the new token is stale.
    let owner = match session {
        Some(session) => {
            session.publish(repo_dir, dest, base_commit, token)?;
            Owner::Session(session.id.to_owned())
        }
        None => Owner::Anonymous,
    };
    write_allocation_record(repo_dir, dest, base_commit, token, owner)?;
    match std::fs::create_dir(dest) {
        Ok(()) => bind_directory(repo_dir, dest, DirectoryId::read(dest)?).map_err(Into::into),
        Err(e) => {
            // Something outside the pool made `dest` since the check, or
            // it cannot be made: the record just written is the only
            // thing this call made.
            remove_allocation_record(repo_dir, dest);
            if e.kind() == io::ErrorKind::AlreadyExists {
                Err(exists())
            } else {
                Err(e.into())
            }
        }
    }
}

/// Whether anything — a directory, a file, a symlink even if dangling — is
/// at `path`.
fn dest_exists(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Write the record that reserves `dest` for the allocation `token` names,
/// marked unfinished; [`finish_allocation_record`] marks it finished.
fn write_allocation_record(
    repo_dir: &Path,
    dest: &Path,
    base_commit: &str,
    token: &str,
    owner: Owner,
) -> io::Result<()> {
    write_allocation_record_file(
        repo_dir,
        &AllocationRecord {
            owner,
            pid: std::process::id(),
            dest_path: dest.to_path_buf(),
            directory: None,
            allocated_at: now_unix_secs(),
            base_commit: base_commit.to_string(),
            finished: false,
            token: Some(token.to_string()),
        },
    )
}

/// Persist the identity while the claim lock is held, before Git runs.
fn bind_directory(repo_dir: &Path, dest: &Path, id: DirectoryId) -> io::Result<()> {
    if !update_allocation_record(repo_dir, dest, |r| r.directory = Some(id))? {
        return Err(io::Error::other("allocation record vanished during claim"));
    }
    Ok(())
}

/// A token naming one allocation, unique across the processes sharing a
/// pool: the pid, the time and a per-process counter.
fn allocation_token() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{nanos}-{n}", std::process::id())
}

fn validate_allocation(repo_dir: &Path, dest: &Path, token: &str) -> io::Result<AllocationRecord> {
    let record = read_allocation_record(&allocation_record_path(repo_dir, dest))?;
    if record.token.as_deref() != Some(token) || !record.validate(dest)? {
        return Err(io::Error::other("stale allocation"));
    }
    Ok(record)
}

/// Whether the record for `dest` is the one the allocation `token` names
/// wrote. Call with the pool lock held, so the answer stays true while the
/// caller acts on it.
fn owns_allocation_record(repo_dir: &Path, dest: &Path, token: &str) -> io::Result<bool> {
    match read_allocation_record(&allocation_record_path(repo_dir, dest)) {
        Ok(record) if record.token.as_deref() == Some(token) => {
            record.validate(dest)?;
            Ok(true)
        }
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// After a failed materialization, remove `dest` and its record under the
/// pool lock, if the record is still the one the allocation `token` names
/// wrote. If it is not, the path was discarded and allocated again
/// meanwhile, and both belong to someone else. Best-effort: anything left
/// carries an unfinished record, which `adopt` refuses and reclaim removes.
fn remove_failed_allocation(repo_dir: &Path, dest: &Path, token: &str) {
    let Ok(_lock) = PoolLock::acquire(repo_dir) else {
        return;
    };
    if owns_allocation_record(repo_dir, dest, token).unwrap_or(false) {
        let _ = std::fs::remove_dir_all(dest);
        remove_allocation_record(repo_dir, dest);
    }
}

/// Mark the record for `dest` unfinished and naming `base_commit`, before
/// [`reuse_at`] moves the clone. Returns the record's token, for
/// [`finish_allocation_record`] to check that the record is still the same
/// one, or `None` if there was no record: with none, no handle can be
/// adopted for `dest`, so there is nothing to mark. Holds the pool lock, as
/// [`finish_allocation_record`] does.
fn unfinish_allocation_record(
    repo_dir: &Path,
    dest: &Path,
    base_commit: &str,
) -> io::Result<Option<Option<String>>> {
    let _lock = PoolLock::acquire(repo_dir)?;
    let mut token = None;
    let found = update_allocation_record(repo_dir, dest, |record| {
        record.finished = false;
        record.base_commit = base_commit.to_string();
        token = record.token.clone();
    })?;
    Ok(found.then_some(token))
}

/// Mark the record for `dest` finished, once an allocation or
/// [`reuse_at`] has left the clone at the commit it records. Holds the pool
/// lock so the write cannot race a release or reclaim removing the record.
///
/// The record must still exist: one that went while the clone was being
/// made was removed by a release or reclaim acting on this clone, and the
/// caller must not report success. The caller passes the record's `token`
/// (an allocation its own, [`reuse_at`] the one it saw when it marked the
/// record unfinished), and the record must still carry it: another means
/// the path was discarded and allocated again meanwhile, and that
/// allocation's record is left alone. `None`, for a record an older binary
/// wrote, checks nothing.
fn finish_allocation_record(repo_dir: &Path, dest: &Path, token: Option<&str>) -> io::Result<()> {
    let _lock = PoolLock::acquire(repo_dir)?;
    match read_allocation_record(&allocation_record_path(repo_dir, dest)) {
        Ok(mut record) if token.is_none() || record.token.as_deref() == token => {
            if !record.validate(dest)? {
                return Err(io::Error::other("allocation directory vanished"));
            }
            record.finished = true;
            write_allocation_record_file(repo_dir, &record)
        }
        Ok(_) => Err(io::Error::other(format!(
            "the allocation record for {} now belongs to another allocation \
             (discarded and allocated again while the clone was being made?)",
            dest.display()
        ))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "the allocation record for {} was removed while the clone was being \
                 made (released or reclaimed meanwhile?)",
                dest.display()
            ),
        )),
        Err(e) => Err(e),
    }
}

/// Rewrite the record for `dest` through `change`. Returns whether there
/// was one to rewrite.
fn update_allocation_record(
    repo_dir: &Path,
    dest: &Path,
    change: impl FnOnce(&mut AllocationRecord),
) -> io::Result<bool> {
    let mut record = match read_allocation_record(&allocation_record_path(repo_dir, dest)) {
        Ok(record) => record,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    change(&mut record);
    write_allocation_record_file(repo_dir, &record)?;
    Ok(true)
}

/// Atomically write `record`, keyed by its `dest_path`. Creates the
/// allocated dir on first use. Tempfile + rename keeps the file
/// torn-free for any concurrent reader.
fn write_allocation_record_file(repo_dir: &Path, record: &AllocationRecord) -> io::Result<()> {
    let alloc_dir = allocated_dir(repo_dir);
    std::fs::create_dir_all(&alloc_dir)?;
    let slot = slot_id_for(&record.dest_path);
    let target = alloc_dir.join(format!("{}.json", slot));

    let envelope = AllocationEnvelope {
        schema_version: ALLOCATION_RECORD_SCHEMA_VERSION,
        record: record.clone(),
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

/// Read a single allocation record. Returns an error for malformed or
/// schema-mismatched files so the caller can decide whether to skip
/// or surface the failure.
fn read_allocation_record(path: &Path) -> io::Result<AllocationRecord> {
    let bytes = std::fs::read(path)?;
    let mut env: AllocationEnvelope = serde_json::from_slice(&bytes).map_err(|e| {
        io::Error::other(format!("parsing allocation record {}: {e}", path.display()))
    })?;
    if env.schema_version == 1 {
        env.record.directory = None;
    } else if env.schema_version == 2 {
        env.record.owner = Owner::Unknown;
    } else if env.schema_version != ALLOCATION_RECORD_SCHEMA_VERSION {
        return Err(io::Error::other(format!(
            "allocation record {} has schema_version {} (expected {})",
            path.display(),
            env.schema_version,
            ALLOCATION_RECORD_SCHEMA_VERSION,
        )));
    }
    Ok(env.record)
}

/// Reclaim every allocation whose `dest_path` lies within `scope`. The
/// caller asserts that nothing there is in use: no process holds a handle
/// to those clones or is allocating or running [`reuse_at`] there. For each
/// record in scope:
///
/// - If the record says the allocation, or a `reuse_at`, did not
///   finish, `dest_path` is force-removed.
/// - Otherwise, if `dest_path` is a valid clone, it is force-cleaned
///   (`git reset --hard HEAD` + `git clean -fd`) and renamed into a
///   fresh recycled slot under `<repo_dir>/clones/`. A missing `.git`
///   permits removal, a redirected or unverifiable worktree stops the pass.
/// - If `dest_path` is gone (record outlived its clone), nothing on
///   disk changes.
///
/// Successfully processed records are removed. Records whose
/// `dest_path` is outside `scope` are left untouched.
///
/// Scope and destinations use physical paths. An unverifiable directory
/// stops the pass with its record intact.
///
/// Returns the number of in-scope records *processed*, regardless of
/// whether they corresponded to a reclaimable slot, a half-formed
/// directory, or a phantom. Errors are propagated — a partial pass is
/// possible (earlier records processed before a later failure).
///
/// Safe to call multiple times; holds the same exclusive `flock` as
/// [`allocate_from`] and [`release_locked`] so it never races their claims. What
/// happens to an allocation or [`reuse_at`] still running in scope,
/// contrary to the caller's assertion, is described at
/// [`RepoPool::reclaim_in`].
///
/// Returns `CloneError`, not `io::Error`, because it propagates
/// [`reclaim_one`]'s errors verbatim. An `io::Result` here would
/// funnel those through `impl From<CloneError> for io::Error`, which
/// flattens every non-`Other` variant to its message text — silently
/// converting a terminal classification into a retryable one for the
/// public wrapper that re-wraps the result.
#[tracing::instrument(
    level = "info",
    name = "reclaim",
    skip(repo_dir, scope),
    fields(repo_dir = %repo_dir.display(), scope = %scope.display())
)]
fn reclaim_in(repo_dir: &Path, scope: &Path) -> Result<usize, CloneError> {
    let scope = physical_path(scope)?;
    info!(
        target: "clone_pool::reclaim",
        scope = %scope.display(),
        "reclaim_in: entry"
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
                    target: "clone_pool::reclaim",
                    path = %path.display(),
                    error = %e,
                    "reclaim_in: corrupt allocation record"
                );
                return Err(e.into());
            }
        };
        scanned += 1;
        // Only touch records whose destination is under `scope`: the
        // caller vouches for that subtree and no other.
        if !record.dest_path.is_absolute()
            || path != allocation_record_path(repo_dir, &record.dest_path)
        {
            return Err(io::Error::other(format!(
                "ambiguous allocation record {}",
                path.display()
            ))
            .into());
        }
        if !record.dest_path.starts_with(&scope) {
            debug!(
                target: "clone_pool::reclaim",
                dest = %record.dest_path.display(),
                decision = "skip",
                reason = "out_of_scope",
                "reclaim_in: record skipped (dest_path outside scope)"
            );
            continue;
        }
        debug!(
            target: "clone_pool::reclaim",
            dest = %record.dest_path.display(),
            pid = record.pid,
            finished = record.finished,
            decision = "reclaim",
            "reclaim_in: reclaiming record in scope"
        );
        reclaim_one(repo_dir, &record)?;
        std::fs::remove_file(&path)?;
        processed += 1;
    }
    info!(
        target: "clone_pool::reclaim",
        scanned = scanned,
        reclaimed = processed,
        "reclaim_in: summary"
    );
    Ok(processed)
}

// ---------------------------------------------------------------
// Public opaque API
// ---------------------------------------------------------------

/// Error returned by fallible clone-pool operations.
///
/// The distinction callers act on is whether a failure is *terminal* —
/// guaranteed not to succeed if retried with the same inputs. The
/// conditions clone-pool states with certainty are
/// [`CloneError::UnresolvableRef`] — a commit-ish that does not resolve
/// will never resolve until the refspec itself is corrected —
/// [`CloneError::UnfinishedAllocation`], from [`RepoPool::adopt`], and
/// [`CloneError::DestinationExists`] and
/// [`CloneError::DestinationAllocated`], from [`RepoPool::allocate`].
/// Every other failure is reported as [`CloneError::Other`], for which
/// a retry *may* help (a transient fetch failure) or may not (a pool never
/// initialized) — clone-pool does not claim to tell those apart. Use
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
    /// [`RepoPool::adopt`] found a clone whose allocation, or whose last
    /// [`AllocatedClone::reuse_at`], never finished: the process doing it
    /// stopped part way. Such a clone can hold the wanted commit while
    /// `HEAD` is elsewhere, so no handle is made for it. Terminal: adopting
    /// it again gives the same answer. Give the path up with
    /// [`RepoPool::discard`] and allocate it afresh, or remove it with the
    /// rest of a finished subtree with [`RepoPool::reclaim_in`]. Removing
    /// only the directory leaves the record, which still reserves the path
    /// ([`CloneError::DestinationAllocated`]).
    UnfinishedAllocation {
        /// The clone that was not adopted.
        path: PathBuf,
    },
    /// [`RepoPool::allocate`] was given a destination where something
    /// already exists: a directory (empty or not, including a live clone),
    /// a file or a symlink. Allocation never writes into, or removes,
    /// anything it did not create, so it leaves the path alone. Terminal:
    /// allocating there again gives the same answer until the path is
    /// removed.
    DestinationExists {
        /// The destination that was refused.
        path: PathBuf,
    },
    /// [`RepoPool::allocate`] was given a destination where nothing exists
    /// but which an allocation record still reserves: its clone was removed
    /// without being released or discarded, perhaps while an allocation or
    /// [`AllocatedClone::reuse_at`] was still running there, or while a
    /// process still held a handle to it. The pool cannot tell whether
    /// anything still uses the path, so it leaves the record as it is.
    /// Terminal: allocating there again gives the same answer until a caller
    /// that knows nothing is using the path gives it up with
    /// [`RepoPool::discard`] or [`RepoPool::reclaim_in`].
    DestinationAllocated {
        /// The destination that was refused.
        path: PathBuf,
        /// The process that allocated the clone, from the record; it may
        /// have exited, and others may have adopted the clone since.
        pid: u32,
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
    /// ([`CloneError::UnresolvableRef`],
    /// [`CloneError::UnfinishedAllocation`],
    /// [`CloneError::DestinationExists`] and
    /// [`CloneError::DestinationAllocated`]). A `true` result
    /// means the failure is not one clone-pool can prove is permanent —
    /// it does **not** guarantee a retry will succeed (the underlying
    /// cause may still be permanent, e.g. a pool never initialized).
    ///
    /// A `fatal: unable to read tree` or `reference is not a tree` failure
    /// is a [`CloneError::Other`] and reports as retryable, although it
    /// indicates a real inconsistency (a corrupted repository, a partial
    /// fetch) that a retry is unlikely to clear. It is rare in practice.
    pub fn is_retryable(&self) -> bool {
        !matches!(
            self,
            CloneError::UnresolvableRef { .. }
                | CloneError::UnfinishedAllocation { .. }
                | CloneError::DestinationExists { .. }
                | CloneError::DestinationAllocated { .. }
        )
    }
}

impl std::fmt::Display for CloneError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CloneError::UnresolvableRef { details, .. } => f.write_str(details),
            CloneError::UnfinishedAllocation { path } => write!(
                f,
                "adopt: the allocation of {} did not finish, so its HEAD may \
                 not be the commit it was allocated at; discard it \
                 (RepoPool::discard, or clone-pool abandon) and allocate it \
                 again",
                path.display()
            ),
            CloneError::DestinationExists { path } => write!(
                f,
                "allocate: {} already exists; allocation needs a path where \
                 nothing exists, and leaves an existing one alone",
                path.display()
            ),
            CloneError::DestinationAllocated { path, pid } => write!(
                f,
                "allocate: {} is reserved by an allocation record (written by \
                 process {pid}), although its clone is gone; once nothing uses \
                 it, give it up with RepoPool::discard (clone-pool abandon)",
                path.display()
            ),
            CloneError::Other(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for CloneError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            CloneError::Other(e) => Some(e),
            CloneError::UnresolvableRef { .. }
            | CloneError::UnfinishedAllocation { .. }
            | CloneError::DestinationExists { .. }
            | CloneError::DestinationAllocated { .. } => None,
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
            CloneError::DestinationExists { .. } => {
                io::Error::new(io::ErrorKind::AlreadyExists, e.to_string())
            }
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
/// Serializes as its root path string (via `serde`), so callers can persist
/// a `Pool` field in their config without writing custom (de)serialization.
/// A path read back goes through [`Pool::open`], so a relative one is made
/// absolute against the current directory then.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "PathBuf", into = "PathBuf")]
pub struct Pool {
    root: PathBuf,
}

impl From<PathBuf> for Pool {
    fn from(root: PathBuf) -> Self {
        Self::open(root)
    }
}

impl From<Pool> for PathBuf {
    fn from(pool: Pool) -> Self {
        pool.root
    }
}

/// `path` made absolute against the current directory, lexically: no
/// filesystem access and no symlink resolution. Handles keep their roots
/// absolute because clone-pool runs git in many directories — a clone, a
/// quarantine, the mirror — and a relative root would name a different place
/// from each. A path that cannot be made absolute (an empty one, or an
/// unreadable current directory) is kept as given.
fn absolute_root(path: &Path) -> PathBuf {
    std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Deserialize a path through [`absolute_root`].
fn deserialize_absolute_root<'de, D>(deserializer: D) -> Result<PathBuf, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let root = PathBuf::deserialize(deserializer)?;
    Ok(absolute_root(&root))
}

/// `source` — a git URL or a local repository path — with a relative local
/// path made absolute by [`absolute_root`], for the same reason roots are:
/// clone-pool hands it to git commands running in the mirror, where a
/// relative path would name somewhere else. URLs and absolute paths are
/// kept as given.
///
/// `source` is a local path by git's own rule: it has no `:`, or a `/`
/// comes before its first `:`. Everything else — `scheme://…`,
/// scp-like `host:path`, `transport::address` — is a URL.
fn absolute_source(source: &str) -> String {
    let local = match (source.find(':'), source.find('/')) {
        (None, _) => true,
        (Some(colon), Some(slash)) => slash < colon,
        (Some(_), None) => false,
    };
    if !local || Path::new(source).is_absolute() {
        return source.to_string();
    }
    absolute_root(Path::new(source))
        .into_os_string()
        .into_string()
        .unwrap_or_else(|_| source.to_string())
}

/// Deserialize an optional upstream through [`absolute_source`].
fn deserialize_absolute_upstream<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let upstream = Option::<String>::deserialize(deserializer)?;
    Ok(upstream.as_deref().map(absolute_source))
}

impl Pool {
    /// Construct a handle for the pool rooted at `path`, made absolute against
    /// the current directory when relative. No filesystem I/O.
    pub fn open(path: impl AsRef<Path>) -> Self {
        Self {
            root: absolute_root(path.as_ref()),
        }
    }

    /// Root directory of the pool. Useful for display in CLI/diagnostics.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Handle for the named repo within this pool. Idempotent — no I/O.
    pub fn repo(&self, name: &str) -> RepoPool {
        RepoPool {
            upstream: None,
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
            .map(|e| RepoPool::open(e.path()))
            .collect())
    }

    /// Remove recycled slots in every initialized repo in the pool. Other
    /// per-repo state (mirror, anchor, allocation records) is preserved.
    pub fn clean_all(&self) -> Result<(), CloneError> {
        for repo in self.repos()? {
            repo.clean()?;
        }
        Ok(())
    }
}

/// A single repo's pool — owns one mirror, recycled slots, anchor, and
/// allocation records. All clones produced by this pool share a single
/// anchor commit (the mirror's HEAD at first allocation), enforced by
/// [`AllocatedClone::release`].
///
/// A handle is unbound, or bound to an upstream source by
/// [`Self::with_upstream`]. Unbound handles serialize as their umbrella
/// directory path string; bound handles as an object holding `root` and
/// `upstream`. Both forms deserialize.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(from = "RepoPoolWire", into = "RepoPoolWire")]
pub struct RepoPool {
    root: PathBuf,
    upstream: Option<String>,
}

/// [`RepoPool`]'s serialized form: a bare path when unbound.
#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum RepoPoolWire {
    Root(PathBuf),
    Bound {
        root: PathBuf,
        #[serde(default)]
        upstream: Option<String>,
    },
}

impl From<RepoPoolWire> for RepoPool {
    fn from(wire: RepoPoolWire) -> Self {
        match wire {
            RepoPoolWire::Root(root) => Self {
                root: absolute_root(&root),
                upstream: None,
            },
            RepoPoolWire::Bound { root, upstream } => Self {
                root: absolute_root(&root),
                upstream: upstream.as_deref().map(absolute_source),
            },
        }
    }
}

impl From<RepoPool> for RepoPoolWire {
    fn from(pool: RepoPool) -> Self {
        match pool.upstream {
            None => Self::Root(pool.root),
            upstream => Self::Bound {
                root: pool.root,
                upstream,
            },
        }
    }
}

/// Result of [`RepoPool::reachable`] — whether a sha is durably held by
/// the pool. Typed so callers branch on a real distinction rather than
/// parsing `git`'s `bad object` stderr.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reachable {
    /// A ref in the pool points directly at the object — a
    /// `refs/retained/merged/<sha>` ledger entry or a live retained WIP
    /// anchor — so it is durably held: a clone can be allocated at it and
    /// a GC preserves it.
    Held,
    /// No ref in the pool points at the object: it is absent, only an
    /// ancestor of a retained ref rather than a retained sha itself, or a
    /// dangling object a GC could prune (e.g. its only retained namespace
    /// was dropped). A caller naming it is not guaranteed to find it —
    /// treat it as permanently unavailable, not a retryable transport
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
/// for a branch ref on the handle's upstream. Idempotent: a branch that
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
    /// Construct a handle for the repo at umbrella directory `repo_dir`, made
    /// absolute against the current directory when relative. No filesystem
    /// I/O. Equivalent to `Pool::open(repo_dir.parent()).repo(repo_dir.file_name())`
    /// but more direct when the caller already has the umbrella path.
    pub fn open(repo_dir: impl AsRef<Path>) -> Self {
        Self {
            root: absolute_root(repo_dir.as_ref()),
            upstream: None,
        }
    }

    /// Bind this handle's upstream operations to `upstream` — a git URL or
    /// a local repository path — without changing the pool's configuration.
    ///
    /// A bound handle resolves names, fetches history, checks fast-forward
    /// eligibility and pushes against `upstream` instead of the mirror's
    /// `origin`. Everything stored stays shared by pool root: the mirror's
    /// objects, retained refs, locks, recycled slots and allocation records.
    /// Clones the handle allocates or adopts, and the handle itself when
    /// serialized, keep the binding. A relative local path is made absolute
    /// against the current directory, when bound and when read back from a
    /// serialized handle; a URL is kept as given.
    ///
    /// A bound handle resolves branch and tag names, `HEAD`, and full or
    /// abbreviated commit ids. Names are asked of `upstream` on every call;
    /// a ref in the mirror, whatever it is named, never answers for one.
    /// Commits it fetches land in the shared mirror through the same
    /// quarantine as every other fetch, and write no ref and no
    /// `FETCH_HEAD`. Operations that name a remote or a source explicitly
    /// (initialization, [`Self::push_retained_branch_to_remote`]) are
    /// unaffected.
    pub fn with_upstream(mut self, upstream: impl Into<String>) -> Self {
        self.upstream = Some(absolute_source(&upstream.into()));
        self
    }

    /// Where this handle's upstream operations go: the bound source, or the
    /// mirror's `origin` URL.
    fn upstream_url(&self) -> io::Result<String> {
        match &self.upstream {
            Some(upstream) => Ok(upstream.clone()),
            None => template_origin_url(&self.root),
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
    /// which fresh slots clone from. Returns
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
    /// whichever branch is checked out there when `init` runs. A source
    /// given as a relative local path is made absolute against the current
    /// directory, and the mirror's `origin` records that absolute path.
    pub fn init(&self, source_url: &str, branch: Option<&str>) -> Result<Sha, CloneError> {
        refuse_legacy_layout(&self.root)?;
        let source_url = &absolute_source(source_url);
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
    /// from. Useful for diagnostics and test
    /// fixtures.
    pub fn source_path(&self) -> PathBuf {
        source_repo(&self.root)
    }

    /// Resolve `branch` to upstream's current tip, land that commit in the
    /// mirror, and return its SHA. Always asks origin: the mirror's own
    /// branch labels are never read back as the answer, so a branch
    /// deleted upstream is an error rather than its last recorded tip.
    /// The mirror must already exist. A bound handle reads the tip from its
    /// upstream and lands the commit without creating a branch label.
    pub fn ensure_branch(&self, branch: &str) -> Result<Sha, CloneError> {
        if self.upstream.is_some() {
            return self.resolve(branch);
        }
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
    ///
    /// A bound handle ([`Self::with_upstream`]) asks its upstream for every
    /// name on every call, so the staleness contract does not apply to it.
    pub fn resolve(&self, refspec: impl AsRef<str>) -> Result<Sha, CloneError> {
        let mirror = source_repo(&self.root);
        match &self.upstream {
            Some(upstream) => resolve_bound(&mirror, refspec.as_ref(), upstream),
            None => resolve_commit(&mirror, refspec.as_ref()),
        }
        .map(Sha::new)
    }

    /// Record `sha` in the durable merged-sha ledger
    /// (`refs/retained/merged/<sha>`). The write-through record of a
    /// merge result: written on every successful merge, never
    /// auto-dropped, and idempotent under replay. If `sha` is
    /// not yet in the pool (a GitHub-created merge oid), it is sha-direct
    /// fetched from origin first; a sha that can't be landed fails
    /// loudly rather than leaving a dangling ledger ref. Errors if this
    /// repo hasn't been [`Self::init`]-ed yet.
    pub fn record_merged(&self, sha: &Sha) -> Result<(), CloneError> {
        record_merged(&self.root, sha.as_str(), self.upstream.as_deref())
    }

    /// Anchor an already-retained `sha` under `namespace`: create a
    /// ref under `namespace`'s encoded prefix (see [`refname::wip_ref`])
    /// so a dependent job holds its own ref on a base a sibling produced,
    /// surviving the producer's teardown drop. `Ok(true)` if anchored,
    /// `Ok(false)` if the object isn't present (a precondition violation —
    /// the base was never retained). Unlike [`Self::retain_commits`],
    /// it transfers no objects and needs no working clone.
    pub fn retain_borrowed(&self, namespace: &str, sha: &Sha) -> Result<bool, CloneError> {
        retain_borrowed(&self.root, namespace, sha.as_str())
    }

    /// Classify whether `sha` is durably retained in this pool. Consults
    /// the retention ledger: [`Reachable::Held`] means a
    /// `refs/retained/merged/<sha>` ledger entry or a retained WIP anchor
    /// points directly at the sha, so a clone can be allocated at it and a
    /// GC preserves it. It checks exact retention, not bare object
    /// presence or ancestry: a sha that is merely an ancestor of a retained
    /// ref, or a dangling object no ref anchors (e.g. one whose only
    /// retained namespace was dropped), is [`Reachable::NotHeld`]. Takes no
    /// locks and mutates nothing. `NotHeld` means a caller naming the sha
    /// is not guaranteed to find it; treat it as permanently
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
    /// recycled slots, then a fresh clone of the mirror. A relative `dest`
    /// is made absolute against the current directory, and the handle and
    /// allocation record hold the path with its parent symlinks resolved.
    /// Directory identity requires a filesystem reporting creation time.
    ///
    /// Nothing may exist at `dest`: a directory (empty or not, including a
    /// live clone), a file or a symlink there is refused with
    /// [`CloneError::DestinationExists`] and left alone. A path an
    /// allocation record still reserves, its clone removed without a
    /// release, is refused with [`CloneError::DestinationAllocated`],
    /// whichever process wrote the record: the pool cannot tell whether
    /// anything still uses it. Give such a path up with [`Self::discard`].
    /// Missing parent directories are created. If identity cannot be
    /// verified, cleanup leaves the directory and record for inspection.
    ///
    /// A `base_commit` shaped like an *abbreviated* sha is checked against
    /// origin first, since a branch origin advertises under that name takes
    /// precedence over the prefix: allocating an abbreviated sha therefore
    /// needs origin reachable, even one that lives only in the pool. A full
    /// sha needs no such check. A bound handle ([`Self::with_upstream`])
    /// asks its source instead, and serves straight from the pool only the
    /// full id of a commit the mirror holds.
    /// Returns an owned handle; dropping it without releasing leaves an
    /// allocation record, which reserves `dest` until the clone is
    /// released, discarded ([`Self::discard`]) or reclaimed
    /// ([`Self::reclaim_in`]).
    pub fn allocate(
        &self,
        dest: &Path,
        base_commit: impl AsRef<str>,
    ) -> Result<AllocatedClone, CloneError> {
        self.allocate_inner(dest, base_commit.as_ref(), None)
    }

    /// Like [`Self::allocate`], with an owner required at release. Use
    /// [`list_ownership`] with the same state directory to find live clones.
    /// The id must be 1–250 ASCII letters, digits, underscores or hyphens,
    /// without a leading hyphen. Invalid ids and index write failures
    /// precede reservation. Callers supply ids on trust.
    pub fn allocate_for_session(
        &self,
        dest: &Path,
        base_commit: impl AsRef<str>,
        state_dir: &Path,
        id: &str,
    ) -> Result<AllocatedClone, CloneError> {
        validate_session_id(id)?;
        self.allocate_inner(dest, base_commit.as_ref(), Some(Session { state_dir, id }))
    }

    fn allocate_inner(
        &self,
        dest: &Path,
        base_commit: &str,
        session: Option<Session<'_>>,
    ) -> Result<AllocatedClone, CloneError> {
        let (dest, token) = allocate_from(
            &self.root,
            dest,
            base_commit,
            self.upstream.as_deref(),
            session,
        )?;
        Ok(AllocatedClone {
            path: dest,
            token: Some(token),
            synthetic: false,
            repo_root: self.root.clone(),
            upstream: self.upstream.clone(),
        })
    }

    /// Reconstruct an [`AllocatedClone`] handle for a clone that was
    /// previously allocated from this repo pool.
    ///
    /// Use this when the original handle was lost (e.g. you persisted
    /// the clone path to a database and want to operate on it later,
    /// or your CLI receives the path as an argument).
    ///
    /// Requires the recorded physical directory and its own Git worktree
    /// with a local `.git` directory. Refuses replacements, leaf symlinks
    /// and records without directory identity. Relative and absolute paths
    /// through the same physical parent address the same allocation.
    ///
    /// Returns [`CloneError::UnfinishedAllocation`] when the record says
    /// the allocation, or a later [`AllocatedClone::reuse_at`], did not
    /// finish: a process killed part way can leave a clone that holds the
    /// commit it was asked for while `HEAD` is somewhere else, or an empty
    /// directory not yet cloned into. Identity is checked before this flag.
    pub fn adopt(&self, clone_dir: impl AsRef<Path>) -> Result<AllocatedClone, CloneError> {
        self.adopt_inner(clone_dir.as_ref(), false)
    }

    /// Like [`Self::adopt`], restricted to anonymous allocations. Check
    /// ownership even before reporting an interrupted allocation.
    pub fn adopt_anonymous(
        &self,
        clone_dir: impl AsRef<Path>,
    ) -> Result<AllocatedClone, CloneError> {
        let _lock = PoolLock::acquire(&self.root)?;
        self.adopt_inner(clone_dir.as_ref(), true)
    }

    fn adopt_inner(&self, clone_dir: &Path, anonymous: bool) -> Result<AllocatedClone, CloneError> {
        let path = destination(clone_dir)?;
        if !path.exists() {
            return Err(CloneError::Other(io::Error::new(
                io::ErrorKind::NotFound,
                format!("adopt: path {} does not exist", path.display()),
            )));
        }
        // The record before the checks of what is on disk: an allocation
        // killed before its clone was made leaves an empty directory, which
        // is unfinished rather than "not a git repo", so the caller discards
        // it and allocates again.
        let record = match read_allocation_record(&allocation_record_path(&self.root, &path)) {
            Ok(record) => record,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Err(CloneError::Other(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!(
                        "adopt: no allocation record for {} in pool {} \
                         (was it allocated from this pool?)",
                        path.display(),
                        self.root.display()
                    ),
                )));
            }
            Err(e) => return Err(e.into()),
        };
        if anonymous && record.owner != Owner::Anonymous {
            return Err(io::Error::other("expected an anonymous allocation").into());
        }
        record.validate(&path)?;
        if !record.finished {
            return Err(CloneError::UnfinishedAllocation { path });
        }
        check_worktree(&path)?;
        Ok(AllocatedClone {
            path,
            token: record.token,
            synthetic: false,
            repo_root: self.root.clone(),
            upstream: self.upstream.clone(),
        })
    }

    /// Throw away the clone at `clone_dir` and its allocation record, for a
    /// clone that cannot be released: one [`Self::adopt`] refuses as
    /// unfinished, one too broken for git to release, or a path whose
    /// clone was already removed. Removes the verified directory, then
    /// the record, both under the pool lock, so the path can be allocated
    /// again at once: removing only the directory would leave a record that
    /// still reserves the path ([`CloneError::DestinationAllocated`]).
    ///
    /// Refuses a missing or mismatched record, a replacement directory,
    /// or a present destination without identity evidence. Unlike `release`, it
    /// keeps nothing and checks for no uncommitted work. Call it only for a
    /// clone nothing is using: an allocation or `reuse_at` still running on
    /// the path would go on working on whatever is allocated there next.
    /// A relative `clone_dir` is made absolute against the current
    /// directory, as [`Self::adopt`] makes it.
    pub fn discard(&self, clone_dir: impl AsRef<Path>) -> Result<(), CloneError> {
        let path = destination(clone_dir.as_ref())?;
        discard(&self.root, &path, DiscardGuard::Any).map_err(CloneError::from)
    }

    /// Recover an idle scratch path, including a broken or unfinished
    /// allocation. Refuses session ownership and unknown owners. As with
    /// [`Self::discard`], the caller must guarantee exclusive use of this
    /// path. An absent record and directory are a no-op. Prefer
    /// [`AllocatedClone::abandon`] when a handle is available.
    pub fn discard_anonymous(&self, clone_dir: impl AsRef<Path>) -> Result<(), CloneError> {
        let path = destination(clone_dir.as_ref())?;
        discard(&self.root, &path, DiscardGuard::Anonymous).map_err(CloneError::from)
    }

    /// Clear a missing anonymous reservation at an exclusively owned idle
    /// path, such as a crash before directory creation. A missing record
    /// and directory are a no-op. Never removes a present directory.
    pub fn clear_missing_anonymous(&self, clone_dir: impl AsRef<Path>) -> Result<(), CloneError> {
        let path = destination(clone_dir.as_ref())?;
        discard(&self.root, &path, DiscardGuard::Missing).map_err(CloneError::from)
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
        retain_commits(&clone.path, &self.root, namespace, commits).map_err(CloneError::from)
    }

    /// Drop every retained ref under `namespace`'s encoded prefix (see
    /// [`refname::wip_prefix`]) in one atomic transaction: every ref goes,
    /// or `Err` and none do. Idempotent when there is nothing to drop. Use
    /// at job teardown to reclaim retained objects.
    pub fn drop_retained(&self, namespace: &str) -> Result<(), CloneError> {
        drop_retained_refs(&self.root, namespace).map_err(CloneError::from)
    }

    /// Stage a retained commit into an existing clone by fetching it
    /// directly from this pool's mirror.
    ///
    /// Use when a caller (rebasing earlier work onto a new target, say)
    /// holds a working clone that was allocated at the new merge
    /// target but also needs an *earlier in-flight* artifact — a
    /// commit that lives only in the pool because it has not yet been
    /// merged to the bare upstream. Without this call the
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
    /// - `Ok(false)` — the pool does not have the commit (or has not
    ///   been initialized). Treat as a precondition
    ///   violation: the commit should have been [`Self::retain_commits`]'d
    ///   before this call. Not retryable in the same sense as a
    ///   transport error — re-fetching cannot conjure the object.
    /// - `Err(CloneError)` — a real fetch failure (transport, lock,
    ///   corruption). Subject to [`CloneError::is_retryable`].
    ///
    /// The clone handle ties the operation to a pool-owned working
    /// directory at the type level. The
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
        clone.validate()?;
        try_fetch_retain_only_commit_into(&self.root, &clone.path, commit.as_str())
            .map_err(CloneError::from)
    }

    /// Returns `Ok(true)` iff the pool's mirror holds the object for
    /// `commit` — a retained commit, or any other commit the mirror has
    /// landed. Pure read; takes no locks; creates no refs; mutates
    /// nothing. Returns `Ok(false)` if the pool has not been initialized.
    ///
    /// Use when a caller needs to test retain reachability without
    /// performing the side-effectful fetch [`Self::stage_retained_commit`]
    /// would do (e.g. checking that a sha supplied from elsewhere is known
    /// before accepting it).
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
        let retain_repo = source_repo(&self.root);
        if !retain_repo.exists() {
            return Ok(false);
        }
        let refname = refname::wip_ref(namespace, sha.as_str())?;
        ref_exists_at(&retain_repo, &refname).map_err(CloneError::from)
    }

    /// GitHub-style pre-merge check: snapshot upstream's current SHA for
    /// `target_branch` and report whether `sha` would land as a fast-
    /// forward. `sha` must be held by the pool's mirror (typically
    /// because [`Self::retain_commits`] was previously called for it).
    ///
    /// The result is advisory only — upstream may move between this call
    /// and [`Self::push_retained_to_upstream`]. The push uses a
    /// compare-and-swap (`--force-with-lease`) so concurrent merges are
    /// rejected rather than overwritten; pass `target_at` from this
    /// result as the push's `expected_target_at` argument.
    ///
    /// **Concurrency.** This temporarily fetches the upstream tip's
    /// objects into the mirror to run an ancestry check. It does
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
        let upstream_url = self.upstream_url()?;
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
    /// Pushes directly from the mirror to the handle's upstream (the
    /// mirror's `origin` when unbound) — no
    /// working clone is allocated. It reads (does not structurally mutate)
    /// the mirror and so does not take the retain lock; reading concurrently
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
        let upstream_url = self.upstream_url()?;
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
        let out = git_command()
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
    /// preconditions (`sha` not present in the mirror, mirror missing)
    /// and unrecoverable I/O. All git-side outcomes —
    /// success, idempotent re-push, lost race, and transport/auth/
    /// server-side errors — are returned as `Ok(RemotePushOutcome)`.
    ///
    /// **Concurrency.** Reads (does not structurally mutate) the
    /// mirror, so does not take the retain lock; the network push must
    /// never run under a held lock anyway.
    ///
    /// `remote_url` is a URL or a local repository path; a relative local
    /// path is made absolute against the current directory.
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
    /// preconditions (`sha` not present in the mirror, mirror missing)
    /// and unrecoverable I/O. All git-side outcomes are
    /// returned as `Ok(RemotePushOutcome)`.
    ///
    /// **Concurrency.** Reads (does not structurally mutate) the
    /// mirror, so does not take the retain lock; the network push must
    /// never run under a held lock anyway.
    ///
    /// `remote_url` is a URL or a local repository path; a relative local
    /// path is made absolute against the current directory.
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
        let remote_url = &absolute_source(remote_url);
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
        let out = git_command()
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

    /// Read the current tip of `branch` on the handle's upstream (the
    /// mirror's `origin` when unbound),
    /// or `None` if the branch does not exist upstream. Pure read
    /// (`git ls-remote`); takes no locks, mutates nothing. Use to resolve a
    /// topic branch's live tip — e.g. when integrating it into another
    /// branch — without going through the mirror's stale branch label.
    pub fn upstream_tip(&self, branch: &str) -> Result<Option<Sha>, CloneError> {
        let upstream_url = self.upstream_url()?;
        Ok(ls_remote_branch(&upstream_url, branch)?.map(Sha::new))
    }

    /// Create `branch` on the handle's upstream (the mirror's `origin` when
    /// unbound) at `base_ref`'s current
    /// tip if it does not already exist. Idempotent: an existing branch is
    /// reported as [`EnsureBranchOutcome::AlreadyExists`] (with its current
    /// tip) and no push happens.
    ///
    /// This is the primitive behind lazy topic-branch creation: a PR job
    /// that targets a not-yet-existing branch creates it here, rooted at the
    /// repo's default branch. `base_ref` is resolved against the upstream
    /// (`ls-remote`), so the branch is rooted at the *live* base tip, not a
    /// stale mirror label.
    ///
    /// The create push is plain (no `--force`): if a concurrent caller
    /// created the branch between the existence probe and the push, the push
    /// is rejected and we re-read, converging on `AlreadyExists`. The new
    /// ref points at an existing upstream commit (the base tip), so no new
    /// objects are transferred — only a ref is written.
    ///
    /// **Concurrency.** Reads/writes the mirror's object DB to stage the
    /// base tip; does not take the retain lock (no retain ref is
    /// involved). The network push must never run under a held lock, and
    /// none is taken here.
    pub fn ensure_upstream_branch(
        &self,
        branch: &str,
        base_ref: &str,
    ) -> Result<EnsureBranchOutcome, CloneError> {
        let upstream_url = self.upstream_url()?;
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
            git_command().current_dir(&template).args([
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

    /// Reclaim every clone this pool allocated whose destination lies
    /// within `scope`: recycle each one that is a finished, valid clone,
    /// remove verified unfinished directories, those missing `.git` and
    /// clones whose reset, clean or retained-ref removal fails,
    /// and drop each processed record, including one whose
    /// clone is already gone. Returns the number of in-scope records
    /// processed.
    ///
    /// The caller asserts that nothing in `scope` is in use: no process
    /// holds a handle to a clone there, or is allocating or running
    /// `reuse_at` there. The pool does not check; whether a clone is in
    /// use is something only the caller knows, since a clone outlives the
    /// process that allocated it whenever another adopts it
    /// ([`Self::adopt`]). Uncommitted work in a reclaimed clone is lost,
    /// as with [`Self::discard`]. Reclaiming a scope where an allocation or
    /// `reuse_at` is still running breaks that promise, with no guarantee
    /// for the outcome: the running operation may fail, may leave a clone
    /// the pool holds no record for (which only removing the directory
    /// frees), or, once the path is allocated again, may run git in the new
    /// clone or in the repository enclosing its still-empty directory.
    ///
    /// There is intentionally no "reclaim everything" variant: requiring a
    /// `scope` makes every caller name the subtree it knows is finished.
    /// Structure your layout so each workflow/session owns a dedicated
    /// directory, then reclaim against that directory once it is done.
    ///
    /// Resolves `scope` against the current directory and follows existing
    /// symlinks. Only recorded physical destinations at or below that
    /// root qualify. An unverifiable identity or ambiguous path stops the
    /// pass with that record intact. Earlier records may already be processed.
    pub fn reclaim_in(&self, scope: &Path) -> Result<usize, CloneError> {
        reclaim_in(&self.root, scope)
    }

    /// Remove this repo's recycled slots. The mirror, anchor, and
    /// allocation records are preserved.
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
/// Dropping without [`Self::release`] or [`Self::release_for_session`]
/// leaves an allocation record, which
/// reserves the path until [`RepoPool::discard`] or
/// [`RepoPool::reclaim_in`] recovers it.
/// `release` is intentionally not run on drop because it can fail in
/// ways callers should not ignore (lock contention, anchor mismatch).
///
/// Implements `Serialize` + `Deserialize` so consumers can pass the
/// typed handle through durable boundaries (workflow journals, IPC,
/// on-disk state) instead of degrading it to a raw path and
/// reconstructing via [`RepoPool::adopt`] on the other side. The wire
/// format encodes the clone path, allocation token, originating pool and
/// the pool handle's upstream binding if it has one, so a deserialized
/// handle keeps its pool and its source. Mutations verify the token and
/// directory identity. Re-adopt handles serialized without a token.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct AllocatedClone {
    #[serde(default)]
    token: Option<String>,
    #[serde(skip)]
    synthetic: bool,
    /// Absolute: made so by [`RepoPool::allocate`] and [`RepoPool::adopt`],
    /// and when read back.
    #[serde(deserialize_with = "deserialize_absolute_root")]
    path: PathBuf,
    /// Made absolute when read back, as [`RepoPool::open`] makes a root.
    #[serde(deserialize_with = "deserialize_absolute_root")]
    repo_root: PathBuf,
    /// Read back as [`RepoPool::with_upstream`] binds it.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_absolute_upstream"
    )]
    upstream: Option<String>,
}

/// Git can discover a containing repository or follow a redirected worktree.
fn check_worktree(path: &Path) -> io::Result<()> {
    if !path
        .join(".git")
        .symlink_metadata()
        .is_ok_and(|m| m.is_dir())
    {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} has no local .git directory", path.display()),
        ));
    }
    // Preserve whitespace in the path, including trailing newlines.
    use std::os::unix::ffi::OsStrExt;
    let root = run_git_logged(
        git_command()
            .args(["rev-parse", "--show-toplevel"])
            .current_dir(path),
        "rev-parse",
        Some(path),
    )?;
    if !root.status.success()
        || root.stdout.strip_suffix(b"\n") != Some(path.as_os_str().as_bytes())
    {
        return Err(io::Error::other(format!(
            "unexpected Git worktree at {}",
            path.display()
        )));
    }
    Ok(())
}

impl AllocatedClone {
    fn validate(&self) -> io::Result<Option<AllocationRecord>> {
        let record = if !self.synthetic {
            let token = self.token.as_deref().ok_or_else(|| {
                io::Error::other("missing allocation token, adopt the clone again")
            })?;
            Some(validate_allocation(&self.repo_root, &self.path, token)?)
        } else {
            None
        };
        check_worktree(&self.path)?;
        Ok(record)
    }

    /// Absolute clone path. Allocation and adoption resolve parent symlinks.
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
        self.validate()?;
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
        self.validate()?;
        reset_to(&self.path, commit.as_ref()).map_err(CloneError::from)
    }

    /// Re-base this clone onto `commit` in place, fetching it if absent,
    /// so the same handle can be reused for a new job without a
    /// release + re-allocate round-trip.
    ///
    /// Unlike [`Self::reset_to`], this takes the pool lock, fetches
    /// `commit` from the mirror if the clone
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
    ///
    /// A clone of a bound handle ([`RepoPool::with_upstream`]) takes a full
    /// id it or the mirror already holds as is — a commit made in the clone,
    /// or a retained one — and otherwise resolves `commit` against its
    /// upstream, landing it in the mirror first.
    ///
    /// The clone's allocation record is marked unfinished just before
    /// `HEAD` moves and finished once the clone is ready, so
    /// [`RepoPool::adopt`] refuses a clone whose `reuse_at` was cut short,
    /// or failed after that point; calling `reuse_at` again finishes it.
    /// A commit found in neither the clone nor the mirror fails before
    /// anything moves.
    pub fn reuse_at(&self, commit: impl AsRef<str>) -> Result<(), CloneError> {
        self.validate()?;
        let input = commit.as_ref();
        let mirror = source_repo(&self.repo_root);
        let commit = match &self.upstream {
            Some(_) if held_full_id(&self.path, input)? || held_full_id(&mirror, input)? => {
                input.to_owned()
            }
            Some(upstream) => resolve_bound(&mirror, input, upstream)?,
            None => input.to_owned(),
        };
        reuse_at(&self.path, &self.repo_root, &commit).map_err(CloneError::from)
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
    ///
    /// The clone's own refs and `HEAD` answer first, so a branch the caller
    /// created in it resolves to that branch. On a miss, a clone of a bound
    /// handle asks its upstream ([`RepoPool::with_upstream`]).
    pub fn resolve(&self, refspec: impl AsRef<str>) -> Result<Sha, CloneError> {
        let refspec = refspec.as_ref();
        if let Some(upstream) = &self.upstream {
            if let Ok(sha) = canonicalize_commit(&self.path, refspec) {
                return Ok(Sha::new(sha));
            }
            return resolve_bound(&self.path, refspec, upstream).map(Sha::new);
        }
        resolve_commit(&self.path, refspec).map(Sha::new)
    }

    /// Fetch from an arbitrary remote into the clone. Runs
    /// `git -C <clone> fetch <remote> <refspec>`.
    ///
    /// `remote` is whatever the caller wants to hand to `git fetch` — a
    /// URL, a local path, or a named remote already configured in the
    /// clone. It is passed through as given, so git resolves a relative
    /// local path from the clone: pass an absolute one. This method does
    /// not add, remove, or otherwise mutate the clone's remote
    /// configuration; managing named remotes is the
    /// caller's responsibility (e.g. via `git -C <clone.path()> remote
    /// add ...` before calling, or by passing a URL directly).
    ///
    /// Use this to bring in history clone-pool does not track — e.g. a
    /// build sandbox that needs to fetch a PR's head ref from a fork's
    /// URL, or a workflow that has pre-configured a named remote and
    /// wants to update a specific refspec from it. To move the clone onto
    /// a commit the pool can serve, use [`Self::reuse_at`]; to bring a
    /// commit the mirror retains into the clone without moving `HEAD`,
    /// use [`Self::stage_retained_commit`].
    pub fn fetch(&self, remote: &str, refspec: &str) -> Result<(), CloneError> {
        self.validate()?;
        run_git(&self.path, &["fetch", remote, refspec]).map_err(CloneError::from)
    }

    /// Fetch `commit` from this clone's pool's mirror into this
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
        self.validate()?;
        try_fetch_retain_only_commit_into(&self.repo_root, &self.path, commit.as_str())
            .map_err(CloneError::from)
    }

    /// Bring every commit retained under `namespace` — and under every
    /// namespace nested in it — into this clone, each with its retained ref,
    /// so whoever works in the clone can read any of them by sha. Returns how
    /// many retained refs the namespace has in the clone afterwards.
    ///
    /// Calling it again brings the clone in line with the namespace as it is
    /// then: commits retained since arrive, and refs dropped since go.
    /// Another namespace is never included, even one whose name starts the
    /// same way. The refs are stripped on release, scoped reclaim or
    /// [`Self::reuse_at`]. The mirror is only read, and no lock is
    /// taken: a retain or drop running at the same moment may be only partly
    /// visible, and the next call catches up.
    ///
    /// Errors when `namespace` is not a legal namespace (see
    /// [`RepoPool::retain_commits`]), when the pool has no mirror yet, or when
    /// the fetch fails.
    pub fn stage_retained_namespace(&self, namespace: &str) -> Result<usize, CloneError> {
        self.validate()?;
        stage_retained_namespace(&self.repo_root, &self.path, namespace).map_err(CloneError::from)
    }

    /// Snapshot of the working tree and index, parsed from
    /// `git status --porcelain=v1 -z`.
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

    /// Return an anonymous clone to the pool. Session allocations require
    /// [`Self::release_for_session`]. Consumes the
    /// handle. Fails if the clone has tracked-file changes or if the
    /// anchor check rejects it (misrouted clone).
    ///
    /// Holds the pool lock for the entire body — anchor check, dirty
    /// check, reset, `git clean -fd`, retained-ref removal and slot rename.
    /// A cleanup error leaves the allocation in place. The `clean -fd`
    /// cost scales with the *untracked* footprint of the clone (build
    /// artifacts, generated files), not tracked changes; for pools
    /// backed by repos with large build trees this can be seconds.
    pub fn release(self) -> Result<(), CloneError> {
        self.release_as(Owner::Anonymous, false)
    }

    /// Recycle this anonymous scratch allocation even with tracked edits.
    /// Verify identity, owner and anchor under the pool lock before reset.
    pub fn release_discarding_changes(self) -> Result<(), CloneError> {
        self.release_as(Owner::Anonymous, true)
    }

    /// Remove an anonymous allocation even if Git cannot open it. Refuses
    /// path reuse, directory replacement and session-owned clones. An
    /// absent record and directory are a no-op.
    pub fn abandon(self) -> Result<(), CloneError> {
        let token = self
            .token
            .as_deref()
            .ok_or_else(|| io::Error::other("missing allocation token"))?;
        discard(&self.repo_root, &self.path, DiscardGuard::Allocation(token))?;
        Ok(())
    }

    /// Release only if this handle still names the allocation and `id`
    /// matches its owner. The session index is pruned on the next listing.
    pub fn release_for_session(self, id: &str) -> Result<(), CloneError> {
        validate_session_id(id)?;
        self.release_as(Owner::Session(id.to_owned()), false)
    }

    fn release_as(self, owner: Owner, discard_edits: bool) -> Result<(), CloneError> {
        let lock = PoolLock::acquire(&self.repo_root)?;
        if self.synthetic && allocation_record_path(&self.repo_root, &self.path).try_exists()? {
            return Err(io::Error::other("test handle cannot release a live allocation").into());
        }
        if let Some(record) = self.validate()? {
            if !record.finished {
                return Err(CloneError::UnfinishedAllocation { path: self.path });
            }
            if record.owner == Owner::Unknown {
                return Err(io::Error::other(
                    "unknown allocation owner: save work and abandon the verified clone",
                )
                .into());
            }
            if record.owner != owner {
                return Err(io::Error::other(
                    "session mismatch: --session must match acquire, including omission",
                )
                .into());
            }
        }
        release_locked(&self.path, &self.repo_root, &lock, discard_edits).map_err(CloneError::from)
    }
}

// ---------------------------------------------------------------
// Internal helpers
// ---------------------------------------------------------------

/// Force-clean a stranded clone at `record.dest_path` and rename it
/// into a fresh recycled slot under `<repo_dir>/clones/`.
///
/// Handles four states `dest` may be in:
///
/// - **Absent.** The owner crashed before materialization started (or
///   after a clean rename). Nothing to do.
/// - **Unfinished.** The record says the allocation or a `reuse_at`
///   did not finish. The directory is removed.
/// - **Finished without `.git`.** Remove the verified directory.
/// - **Finished with `.git`.** Verify the worktree, then recycle it
///   if cleanup succeeds or remove it if cleanup fails.
fn reclaim_one(repo_dir: &Path, record: &AllocationRecord) -> Result<(), CloneError> {
    let dest = &record.dest_path;
    if !record.validate(dest)? {
        return Ok(());
    }
    // An allocation or `reuse_at` that never finished may have stopped
    // anywhere in its git work, so nothing about the clone is vouched
    // for: scrap it rather than recycle it.
    if !record.finished {
        std::fs::remove_dir_all(dest)?;
        return Ok(());
    }
    // Without its own `.git`, git run in `dest` would find and reset
    // whatever repository encloses it; and it is no clone to recycle.
    if !dest_exists(&dest.join(".git"))? {
        std::fs::remove_dir_all(dest)?;
        return Ok(());
    }
    check_worktree(dest)?;
    // The caller vouched for an idle scope, so discard tracked edits
    // and dispose of the clone if any cleanup step fails.
    if sanitize_clone(dest).is_err() {
        std::fs::remove_dir_all(dest)?;
        return Ok(());
    }
    move_to_slot(dest, repo_dir)?;
    Ok(())
}

/// A single acquired-but-not-yet-released clone, owned by one session.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct OwnershipRecord {
    /// Root of the pool directory the clone was allocated from.
    pub pool_dir: PathBuf,
    /// Name of the repo within the pool.
    pub name: String,
    /// Absolute destination of the allocated clone.
    pub dest: PathBuf,
    /// Commit SHA the clone was checked out to at acquisition time.
    pub commit: String,
    /// Unix timestamp (seconds) when the record was created.
    pub acquired_at: u64,
}

impl OwnershipRecord {
    /// Describe a clone to repair its session index with [`record_ownership`].
    /// Only [`RepoPool::allocate_for_session`] can establish ownership.
    pub fn new(pool_dir: PathBuf, name: String, dest: PathBuf, commit: String) -> Self {
        Self {
            pool_dir,
            name,
            dest,
            commit,
            acquired_at: now_unix_secs(),
        }
    }
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct IndexEntry {
    #[serde(flatten)]
    record: OwnershipRecord,
    #[serde(default)]
    token: Option<String>,
}

struct Session<'a> {
    state_dir: &'a Path,
    id: &'a str,
}

fn validate_session_id(id: &str) -> io::Result<()> {
    if id.is_empty()
        || id.len() > 250
        || id.starts_with('-')
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid session id: {id:?}"),
        ));
    }
    Ok(())
}

impl Session<'_> {
    fn path(&self) -> PathBuf {
        self.state_dir.join(format!("{}.json", self.id))
    }

    fn read(&self) -> io::Result<Vec<IndexEntry>> {
        match std::fs::read(self.path()) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    fn update(&self, change: impl FnOnce(&mut Vec<IndexEntry>)) -> io::Result<()> {
        let path = self.path();
        let _lock = PoolLock::acquire_session(&path)?;
        let mut records = self.read()?;
        change(&mut records);
        let mut tmp = tempfile::NamedTempFile::new_in(self.state_dir)?;
        serde_json::to_writer_pretty(&mut tmp, &records)?;
        tmp.as_file().sync_all()?;
        tmp.persist(path)?;
        Ok(())
    }

    fn publish(&self, repo_dir: &Path, dest: &Path, commit: &str, token: &str) -> io::Result<()> {
        let root = repo_dir.canonicalize()?;
        let (Some(pool), Some(name)) = (root.parent(), root.file_name().and_then(|n| n.to_str()))
        else {
            return Err(io::Error::other("invalid repo directory"));
        };
        self.update(|records| {
            records.retain(|r| {
                r.record.dest != dest || r.record.pool_dir != pool || r.record.name != name
            });
            records.push(IndexEntry {
                record: OwnershipRecord::new(
                    pool.to_owned(),
                    name.into(),
                    dest.to_owned(),
                    commit.into(),
                ),
                token: Some(token.into()),
            });
        })
    }
}

impl IndexEntry {
    fn live(&self, id: &str) -> io::Result<bool> {
        let Some(token) = &self.token else {
            return Ok(false);
        };
        let row = &self.record;
        if !row.pool_dir.is_absolute()
            || !row.dest.is_absolute()
            || Path::new(&row.name).file_name() != Some(row.name.as_ref())
        {
            return Ok(false);
        }
        let repo = row.pool_dir.join(&row.name);
        if !repo.try_exists()? {
            return Ok(false);
        }
        let _lock = PoolLock::acquire(&repo)?;
        let record = match read_allocation_record(&allocation_record_path(&repo, &row.dest)) {
            Ok(record) => record,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        if record.token.as_ref() != Some(token)
            || !matches!(record.owner, Owner::Session(ref owner) if owner == id)
        {
            return Ok(false);
        }
        record.validate(&row.dest)
    }
}

/// Repair an index from an existing session allocation. A path alone
/// cannot claim an anonymous allocation or transfer another owner's clone.
pub fn record_ownership(
    state_dir: &Path,
    session_id: &str,
    record: OwnershipRecord,
) -> Result<(), CloneError> {
    validate_session_id(session_id)?;
    let repo = record.pool_dir.join(record.name).canonicalize()?;
    let dest = destination(&record.dest)?;
    let _lock = PoolLock::acquire(&repo)?;
    let allocation = read_allocation_record(&allocation_record_path(&repo, &dest))?;
    if !allocation.validate(&dest)? || allocation.owner != Owner::Session(session_id.to_owned()) {
        return Err(io::Error::other("no matching session allocation").into());
    }
    let token = allocation
        .token
        .as_deref()
        .ok_or_else(|| io::Error::other("missing allocation token"))?;
    Session {
        state_dir,
        id: session_id,
    }
    .publish(&repo, &dest, &allocation.base_commit, token)?;
    Ok(())
}

/// Prune stale ownership entries after release. Refuse to clear an active
/// allocation, including a newer one that reused the same path.
pub fn clear_ownership(state_dir: &Path, session_id: &str, dest: &Path) -> Result<(), CloneError> {
    if list_ownership(state_dir, session_id)?
        .iter()
        .any(|r| r.dest == dest)
    {
        return Err(io::Error::other("cannot clear an active allocation").into());
    }
    Ok(())
}

/// List allocations whose owner, token and physical destination match this
/// session's index. Prune stale and tokenless entries on read. An unfinished
/// reservation with a verified directory stays visible until recovery.
pub fn list_ownership(
    state_dir: &Path,
    session_id: &str,
) -> Result<Vec<OwnershipRecord>, CloneError> {
    validate_session_id(session_id)?;
    let session = Session {
        state_dir,
        id: session_id,
    };
    // Atomic replacement gives us a snapshot without holding a session
    // lock across pool locks. Merge deletions into the latest index so
    // another allocation at the same path survives concurrent pruning.
    let mut live = Vec::new();
    let mut stale = Vec::new();
    for record in session.read()? {
        if record.live(session_id)? {
            live.push(record.record);
        } else {
            stale.push(record);
        }
    }
    if !stale.is_empty() {
        session.update(|records| records.retain(|r| !stale.contains(r)))?;
    }
    Ok(live)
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
        AllocatedClone {
            path,
            token: None,
            synthetic: true,
            repo_root,
            upstream: None,
        }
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

    /// Points `GIT_CONFIG_GLOBAL` at a file for as long as it lives and
    /// restores the previous value on drop, panics included. The variable
    /// is process-global, so only a test running under [`run_isolated`]
    /// may hold one.
    struct GitConfigGlobalGuard(Option<std::ffi::OsString>);

    impl GitConfigGlobalGuard {
        fn set(config: &Path) -> Self {
            let guard = Self(std::env::var_os("GIT_CONFIG_GLOBAL"));
            std::env::set_var("GIT_CONFIG_GLOBAL", config);
            guard
        }
    }

    impl Drop for GitConfigGlobalGuard {
        fn drop(&mut self) {
            match self.0.take() {
                Some(prev) => std::env::set_var("GIT_CONFIG_GLOBAL", prev),
                None => std::env::remove_var("GIT_CONFIG_GLOBAL"),
            }
        }
    }

    /// Parks every fetch served from one repo until the test releases
    /// it, so a test can hold a pool operation inside its slow phase for
    /// as long as it needs, with no sleeps and no timing assumptions.
    ///
    /// It installs an `uploadpack.packObjectsHook`. Git honors that key
    /// only from protected configuration, so it goes in through
    /// `GIT_CONFIG_GLOBAL` (see [`GitConfigGlobalGuard`]), and a test that
    /// arms a gate must run under [`run_isolated`]. The config file holds
    /// only the hook, so set up any commits before arming. Git runs the
    /// hook with the served git dir as its cwd. The hook parks only when
    /// that directory holds the gate's sentinel, so fetches from every
    /// other repo go straight through. Each parked hook leaves a marker
    /// file, which [`PackGate::wait_parked`] counts. Hooks park only while
    /// the gate's `hold` file exists. Releasing the gate deletes it, and
    /// so does dropping the gate or deleting the test's temp directory.
    /// A failing test therefore never leaves git parked, whichever of the
    /// two is dropped first. The hook also gives up on its own after 30
    /// minutes.
    struct PackGate {
        started: PathBuf,
        hold: PathBuf,
        _config: GitConfigGlobalGuard,
    }

    impl PackGate {
        /// Arm the gate for fetches served from `served_git_dir` (the
        /// `.git` dir of a non-bare repo, or a bare repo itself).
        fn arm(tmp: &Path, served_git_dir: &Path) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let gate = tmp.join("pack-gate");
            let started = gate.join("started");
            fs::create_dir_all(&started).unwrap();
            let hold = gate.join("hold");
            fs::write(&hold, b"").unwrap();
            let hook = gate.join("hook.sh");
            fs::write(
                &hook,
                format!(
                    "#!/bin/sh\n\
                     if [ -f \"$(pwd)/pack-gate-sentinel\" ] && [ -e '{hold}' ]; then\n\
                     \t: > '{started}/'$$\n\
                     \ti=0\n\
                     \twhile [ -e '{hold}' ] && [ \"$i\" -lt 18000 ]; do\n\
                     \t\tsleep 0.1\n\
                     \t\ti=$((i + 1))\n\
                     \tdone\n\
                     fi\n\
                     exec \"$@\"\n",
                    hold = hold.display(),
                    started = started.display(),
                ),
            )
            .unwrap();
            fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
            let config = gate.join("global.gitconfig");
            fs::write(
                &config,
                format!("[uploadpack]\n\tpackObjectsHook = {}\n", hook.display()),
            )
            .unwrap();
            fs::write(served_git_dir.join("pack-gate-sentinel"), b"").unwrap();
            Self {
                started,
                hold,
                _config: GitConfigGlobalGuard::set(&config),
            }
        }

        /// How many fetches have parked at the gate so far. None leaves
        /// before the gate is released, so before then this is also the
        /// number parked right now.
        fn parked(&self) -> usize {
            fs::read_dir(&self.started).unwrap().count()
        }

        /// Wait until `n` fetches are parked at once. Stops early if
        /// `gave_up` returns true (say, a worker finished without
        /// parking) or `within` runs out. Returns the number parked when
        /// it stopped.
        fn wait_parked(
            &self,
            n: usize,
            within: std::time::Duration,
            gave_up: impl Fn() -> bool,
        ) -> usize {
            let deadline = std::time::Instant::now() + within;
            loop {
                let parked = self.parked();
                if parked >= n || gave_up() || std::time::Instant::now() > deadline {
                    return parked;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }

        /// Let every parked fetch, and every later one, through.
        fn release(&self) {
            fs::remove_file(&self.hold).unwrap();
        }
    }

    impl Drop for PackGate {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.hold);
        }
    }

    /// Whether the test can take `repo_dir`'s pool lock within `within`.
    /// It polls `flock(LOCK_EX|LOCK_NB)` on its own open file description
    /// and releases the lock as soon as one probe gets it. Waiting is
    /// what keeps this independent of load. A starved machine may need
    /// many probes before the probing thread runs at a moment when the
    /// lock is free, but a lock that someone keeps holding never
    /// succeeds.
    fn pool_lock_taken_within(repo_dir: &Path, within: std::time::Duration) -> bool {
        let probe = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock_path(repo_dir))
            .unwrap();
        let deadline = std::time::Instant::now() + within;
        loop {
            // SAFETY: `probe` owns the fd for the call's duration.
            if unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                // SAFETY: as above.
                unsafe { libc::flock(probe.as_raw_fd(), libc::LOCK_UN) };
                return true;
            }
            if std::time::Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }

    /// How long a lock-scope test waits for its workers to park at a
    /// [`PackGate`], and then for [`pool_lock_taken_within`] to take the
    /// pool lock. Neither one judges speed. The outcome depends only on
    /// whether the lock is free while the workers are parked, and these
    /// limits exist only so a broken test ends instead of hanging. A lock
    /// regression fails at the probe limit. The park limit only stops a
    /// worker that is stuck.
    ///
    /// Both limits leave wide margins over what heavy load needs. In 384
    /// runs of 16 parallel copies of this suite pinned to one CPU
    /// (`taskset -c N`, `--test-threads=28`), the slowest park took 82s
    /// and the slowest probe 15s. That probe was in the allocate test,
    /// waiting for other allocators to finish their claims.
    const LOCK_SCOPE_PARK_LIMIT: std::time::Duration = std::time::Duration::from_secs(600);
    const LOCK_SCOPE_PROBE_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);
    use std::fs;

    fn create_source_repo(dir: &Path) -> PathBuf {
        let source = dir.join("source.git");
        let work = dir.join("source-work");

        git_command()
            .args(["init", "--bare"])
            .arg(&source)
            .output()
            .unwrap();
        git_command()
            .args(["clone"])
            .arg(&source)
            .arg(&work)
            .output()
            .unwrap();
        git_command()
            .args(["config", "user.email", "test@test.com"])
            .current_dir(&work)
            .output()
            .unwrap();
        git_command()
            .args(["config", "user.name", "Test"])
            .current_dir(&work)
            .output()
            .unwrap();
        fs::write(work.join("README.md"), "# Test\n").unwrap();
        git_command()
            .args(["add", "."])
            .current_dir(&work)
            .output()
            .unwrap();
        git_command()
            .args(["commit", "-m", "initial"])
            .current_dir(&work)
            .output()
            .unwrap();
        git_command()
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
        let clone_out = git_command()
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

    /// A finished allocation's record says so; a record written before the
    /// flag existed reads as finished, so a clone held across an upgrade
    /// stays adoptable.
    #[test]
    fn adopt_reads_a_record_without_the_finished_flag_as_finished() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));
        let dest = tmp.path().join("alloc");
        let pool = Pool::open(tmp.path()).repo("repo");
        pool.allocate(&dest, &base).unwrap();

        let record_path = allocation_record_path(&rd, &dest);
        let mut json: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&record_path).unwrap()).unwrap();
        assert_eq!(json["finished"], serde_json::Value::Bool(true));
        json.as_object_mut().unwrap().remove("finished");
        std::fs::write(&record_path, serde_json::to_vec(&json).unwrap()).unwrap();

        let clone = pool
            .adopt(&dest)
            .expect("a record without the flag is finished");
        assert_eq!(clone.head().unwrap(), base);
    }

    /// `adopt` refuses a clone whose record says it is unfinished, with a
    /// terminal error naming it. Removing only the directory leaves the
    /// record reserving the path; discarding it frees the path to be
    /// allocated again.
    #[test]
    fn adopt_refuses_an_unfinished_allocation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));
        let dest = tmp.path().join("alloc");
        let pool = Pool::open(tmp.path()).repo("repo");
        pool.allocate(&dest, &base).unwrap();
        unfinish_allocation_record(&rd, &dest, base.as_str()).unwrap();

        let err = pool.adopt(&dest).unwrap_err();
        assert!(
            matches!(&err, CloneError::UnfinishedAllocation { path } if *path == dest),
            "{err:?}"
        );
        assert!(!err.is_retryable());
        assert!(
            err.to_string().contains(&dest.display().to_string()),
            "{err}"
        );

        std::fs::remove_dir_all(&dest).unwrap();
        let err = pool.allocate(&dest, &base).unwrap_err();
        assert!(
            matches!(err, CloneError::DestinationAllocated { .. }),
            "the record still reserves the path: {err:?}"
        );

        pool.discard(&dest).unwrap();
        pool.allocate(&dest, &base).unwrap();
        pool.adopt(&dest).expect("the new allocation is adoptable");
    }

    /// Finishing an allocation whose record was removed meanwhile (a
    /// release or reclaim took the destination) is an error, and leaves the
    /// destination alone: it may hold another allocation by then.
    #[test]
    fn finishing_a_removed_record_fails_and_touches_nothing() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));
        let dest = tmp.path().join("alloc");
        let pool = Pool::open(tmp.path()).repo("repo");
        pool.allocate(&dest, &base).unwrap();
        remove_allocation_record(&rd, &dest);

        let err = finish_allocation_record(&rd, &dest, None).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        assert!(dest.join(".git").exists(), "the destination is left alone");
        assert!(
            !allocation_record_path(&rd, &dest).exists(),
            "no record is recreated"
        );
    }

    /// `reuse_at` to a commit neither the clone nor the mirror holds fails
    /// before anything moves, and leaves the clone adoptable where it was.
    #[test]
    fn reuse_at_an_unknown_commit_leaves_the_clone_adoptable() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));
        let dest = tmp.path().join("alloc");
        let pool = Pool::open(tmp.path()).repo("repo");
        let clone = pool.allocate(&dest, &base).unwrap();

        let err = clone
            .reuse_at("0123456789abcdef0123456789abcdef01234567")
            .unwrap_err();
        assert!(err.to_string().contains("neither the clone"), "{err}");

        let adopted = pool.adopt(&dest).expect("nothing moved, so adoptable");
        assert_eq!(adopted.head().unwrap(), base);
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
        git_command()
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

    #[test]
    fn allocated_clone_status_preserves_paths() {
        use std::os::unix::ffi::OsStrExt;

        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let base = head_commit(&source_repo(&rd));
        let clone = Pool::open(tmp.path())
            .repo("repo")
            .allocate(&tmp.path().join("alloc"), &base)
            .unwrap();

        let mut names = vec![
            PathBuf::from("two words"),
            PathBuf::from("a -> b"),
            PathBuf::from("tab\there"),
            PathBuf::from("line\nbreak"),
            PathBuf::from("a\"quote"),
            PathBuf::from(std::ffi::OsStr::from_bytes(b"raw\xff")),
        ];
        for name in &names {
            fs::write(clone.path().join(name), "scratch").unwrap();
        }
        assert!(!clone.has_uncommitted_changes().unwrap());
        let mut status = clone.status().unwrap();
        names.sort();
        status.untracked.sort();
        assert_eq!(status.untracked, names);

        let dest = "renamed -> file\n";
        run_git(clone.path(), &["config", "status.renames", "true"]).unwrap();
        run_git(clone.path(), &["mv", "README.md", dest]).unwrap();
        fs::write(clone.path().join(dest), "unstaged edit").unwrap();
        assert!(clone.has_uncommitted_changes().unwrap());
        let mut status = clone.status().unwrap();
        status.untracked.sort();
        assert_eq!(status.untracked, names);
        assert_eq!(status.staged, [PathBuf::from(dest)]);
        assert_eq!(status.modified, [PathBuf::from(dest)]);
        assert!(status.deleted.is_empty());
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
        let s = parse_status_porcelain(b"D  gone.txt\0");
        assert_eq!(s.staged, vec![PathBuf::from("gone.txt")]);
        assert_eq!(s.deleted, vec![PathBuf::from("gone.txt")]);
        assert!(s.modified.is_empty());
        assert!(s.untracked.is_empty());

        // Added to index then deleted in worktree.
        let s = parse_status_porcelain(b"AD added_then_gone.txt\0");
        assert_eq!(s.staged, vec![PathBuf::from("added_then_gone.txt")]);
        assert_eq!(s.deleted, vec![PathBuf::from("added_then_gone.txt")]);

        // Sources can look like status records. Skip exactly one per rename or copy.
        let s = parse_status_porcelain(
            b"R  new.txt\0?? old.txt\0C  copy.txt\0 M source.txt\0MM a -> b\0",
        );
        assert_eq!(
            s.staged,
            ["new.txt", "copy.txt", "a -> b"].map(PathBuf::from)
        );
        assert_eq!(s.modified, [PathBuf::from("a -> b")]);
        assert!(s.untracked.is_empty());

        // Untracked never co-occurs with other buckets.
        let s = parse_status_porcelain(b"?? scratch.txt\0");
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
        let artifact2 = build_and_retain_artifact(tmp.path(), &pool, &artifact1, "v2");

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
        git_command()
            .args(["init", "--bare"])
            .arg(path)
            .output()
            .unwrap();
        path.to_string_lossy().to_string()
    }

    /// Helper: `git show-ref <ref>` on a bare repo, returns the SHA or
    /// `None` if the ref doesn't exist.
    fn show_ref(bare: &Path, refname: &str) -> Option<String> {
        let out = git_command()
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
        let rd = setup_repo(tmp.path(), "repo", &source);

        // Recorded as a finished clone, so only its contents are wrong.
        let bare_dir = tmp.path().join("not-a-repo");
        std::fs::create_dir(&bare_dir).unwrap();
        write_record_with_pid(&rd, &bare_dir, "abc123", std::process::id());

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
        let fsck = git_command()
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

        let err = record_merged(&rd, sha.as_str(), None)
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
        git_command()
            .args(["config", "user.email", "test@test.com"])
            .current_dir(&wip_clone)
            .output()
            .unwrap();
        git_command()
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

    /// Regression: after `allocate` materializes via the retained-commit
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
        git_command()
            .args(["config", "user.email", "test@test.com"])
            .current_dir(&wip_clone)
            .output()
            .unwrap();
        git_command()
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
        let check = git_command()
            .args(["rev-parse", "--verify", &other_ref])
            .current_dir(&dest)
            .output()
            .unwrap();
        assert!(
            !check.status.success(),
            "other namespace's retained ref must not appear in dest"
        );
    }

    /// Regression: even if a clone somehow carries `refs/retained/**`
    /// refs at release time, `release` must strip them before the slot
    /// rename so the recycled slot never serves stale retained refs to
    /// the next allocator. Simulates the leak by writing a retained ref
    /// directly into the clone.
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

        // Plant a refs/retained/** ref pointing at HEAD, simulating any
        // code path that writes retained refs into a clone.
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
        let check = git_command()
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
        let check2 = git_command()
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
        git_command()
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

    /// Reclaim takes the caller's word that its scope is unused: it reclaims
    /// a clone in scope though the process that allocated it is alive.
    #[test]
    fn reclaim_in_reclaims_a_live_processs_allocation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "myrepo", &source);
        let commit = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("live");
        allocate(&rd, &dest, &commit).unwrap();

        let count = reclaim_in(&rd, tmp.path()).unwrap();
        assert_eq!(count, 1);
        assert!(!dest.exists());
        assert_eq!(count_records(&allocated_dir(&rd)), 0);
        assert_eq!(count_slots(&rd), 1);
    }

    /// Helper: write a finished allocation record by hand with an
    /// arbitrary PID, as a process that crashed after allocating leaves
    /// one.
    fn write_record_with_pid(repo_dir: &Path, dest: &Path, commit: impl AsRef<str>, pid: u32) {
        let commit = commit.as_ref();
        let alloc_dir = allocated_dir(repo_dir);
        std::fs::create_dir_all(&alloc_dir).unwrap();
        let slot = slot_id_for(dest);
        let target = alloc_dir.join(format!("{}.json", slot));
        let envelope = AllocationEnvelope {
            schema_version: ALLOCATION_RECORD_SCHEMA_VERSION,
            record: AllocationRecord {
                owner: Owner::Anonymous,
                pid,
                dest_path: dest.to_path_buf(),
                directory: DirectoryId::read(dest).ok(),
                allocated_at: now_unix_secs(),
                base_commit: commit.to_string(),
                finished: true,
                token: Some(allocation_token()),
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

    /// The raw bytes of the allocation record for `dest`, to show a refused
    /// allocation left another allocation's record exactly as it was.
    fn record_bytes(rd: &Path, dest: &Path) -> Vec<u8> {
        std::fs::read(allocation_record_path(rd, dest)).unwrap()
    }

    /// Release a clone of the mirror so the pool holds one recycled slot.
    fn seed_recycled_slot(tmp: &Path, rd: &Path) {
        let first = tmp.join("seed");
        clone_local(&source_repo(rd), &first).unwrap();
        release(&first, rd).unwrap();
        assert_eq!(count_slots(rd), 1);
    }

    /// An existing directory at `dest` is refused, on both the recycled-slot
    /// and the fresh-clone path: nothing in it is touched, no record is
    /// written, and a recycled slot stays in the pool.
    #[test]
    fn allocate_refuses_an_existing_directory() {
        for recycled in [false, true] {
            let tmp = tempfile::TempDir::new().unwrap();
            let source = create_source_repo(tmp.path());
            let rd = setup_repo(tmp.path(), "repo", &source);
            let commit = head_commit(&source_repo(&rd));
            if recycled {
                seed_recycled_slot(tmp.path(), &rd);
            }

            let dest = tmp.path().join("mine");
            std::fs::create_dir(&dest).unwrap();
            std::fs::write(dest.join("keep.txt"), "precious").unwrap();

            let err = allocate(&rd, &dest, &commit).expect_err("allocate must refuse");
            assert!(
                matches!(&err, CloneError::DestinationExists { path } if path == &dest),
                "recycled={recycled}: expected DestinationExists, got {err:?}"
            );
            assert!(!err.is_retryable(), "an existing destination is terminal");
            assert_eq!(
                std::fs::read_to_string(dest.join("keep.txt")).unwrap(),
                "precious",
                "recycled={recycled}: the caller's file must survive"
            );
            assert!(
                !allocation_record_path(&rd, &dest).exists(),
                "recycled={recycled}: a refused allocation writes no record"
            );
            assert_eq!(
                count_slots(&rd),
                usize::from(recycled),
                "recycled={recycled}: a refused allocation claims no slot"
            );
        }
    }

    /// An empty directory, a plain file and a dangling symlink at `dest` are
    /// refused too, and left in place.
    #[test]
    fn allocate_refuses_an_empty_directory_a_file_or_a_symlink() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let commit = head_commit(&source_repo(&rd));

        let empty = tmp.path().join("empty");
        std::fs::create_dir(&empty).unwrap();
        let file = tmp.path().join("file");
        std::fs::write(&file, "data").unwrap();
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(tmp.path().join("nowhere"), &link).unwrap();

        for dest in [&empty, &file, &link] {
            let err = allocate(&rd, dest, &commit).expect_err("allocate must refuse");
            assert!(
                matches!(err, CloneError::DestinationExists { .. }),
                "{}: expected DestinationExists, got {err:?}",
                dest.display()
            );
            assert!(!allocation_record_path(&rd, dest).exists());
        }
        assert!(empty.is_dir());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "data");
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
    }

    /// A second allocation onto a live clone's path fails, and the live clone
    /// and its record are untouched: it can still be adopted.
    #[test]
    fn allocate_refuses_a_live_clones_path() {
        for recycled in [false, true] {
            let tmp = tempfile::TempDir::new().unwrap();
            let source = create_source_repo(tmp.path());
            let rd = setup_repo(tmp.path(), "repo", &source);
            let commit = head_commit(&source_repo(&rd));

            let dest = tmp.path().join("live");
            allocate(&rd, &dest, &commit).unwrap();
            std::fs::write(dest.join("work.txt"), "in progress").unwrap();
            let record = record_bytes(&rd, &dest);
            if recycled {
                seed_recycled_slot(tmp.path(), &rd);
            }

            let err = allocate(&rd, &dest, &commit).expect_err("allocate must refuse");
            assert!(
                matches!(err, CloneError::DestinationExists { .. }),
                "recycled={recycled}: expected DestinationExists, got {err:?}"
            );
            assert_eq!(
                std::fs::read_to_string(dest.join("work.txt")).unwrap(),
                "in progress"
            );
            assert_eq!(head_commit(&dest), commit);
            assert_eq!(
                record_bytes(&rd, &dest),
                record,
                "the live record is untouched"
            );
            assert_eq!(count_slots(&rd), usize::from(recycled));
            RepoPool::open(&rd).adopt(&dest).unwrap();
        }
    }

    /// A record, finished or not, still reserves its path after the clone
    /// directory has gone without a release: allocating there is refused, as
    /// terminal, and the record is left as it was rather than overwritten or
    /// removed. `discard` gives the path up, and it can then be allocated
    /// again.
    #[test]
    fn allocate_refuses_a_path_with_a_record_until_it_is_discarded() {
        for finished in [true, false] {
            let tmp = tempfile::TempDir::new().unwrap();
            let source = create_source_repo(tmp.path());
            let rd = setup_repo(tmp.path(), "repo", &source);
            let commit = head_commit(&source_repo(&rd));

            let dest = tmp.path().join("live");
            allocate(&rd, &dest, &commit).unwrap();
            if !finished {
                unfinish_allocation_record(&rd, &dest, commit.as_str()).unwrap();
            }
            std::fs::remove_dir_all(&dest).unwrap();
            let record = record_bytes(&rd, &dest);

            let err = allocate(&rd, &dest, &commit).expect_err("allocate must refuse");
            match &err {
                CloneError::DestinationAllocated { path, pid } => {
                    assert_eq!(path, &dest);
                    assert_eq!(*pid, std::process::id());
                }
                other => {
                    panic!("finished={finished}: expected DestinationAllocated, got {other:?}")
                }
            }
            assert!(!err.is_retryable(), "only giving the path up frees it");
            assert!(!dest.exists(), "a refused allocation creates nothing");
            assert_eq!(
                record_bytes(&rd, &dest),
                record,
                "the live record is untouched"
            );

            RepoPool::open(&rd).discard(&dest).unwrap();
            assert!(!allocation_record_path(&rd, &dest).exists());
            allocate(&rd, &dest, &commit).unwrap();
            assert_eq!(head_commit(&dest), commit, "finished={finished}");
        }
    }

    /// `discard` removes a clone and its record, so the path can be
    /// allocated again at once, though the clone's owner is still alive.
    #[test]
    fn discard_removes_a_clone_and_its_record() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let commit = head_commit(&source_repo(&rd));
        let pool = RepoPool::open(&rd);

        let dest = tmp.path().join("broken");
        allocate(&rd, &dest, &commit).unwrap();
        std::fs::write(dest.join("README.md"), "uncommitted").unwrap();
        std::fs::remove_file(dest.join(".git/HEAD")).unwrap();

        pool.discard(&dest).unwrap();
        assert!(!dest.exists());
        assert!(!allocation_record_path(&rd, &dest).exists());
        assert_eq!(count_slots(&rd), 0, "a discarded clone is not recycled");

        allocate(&rd, &dest, &commit).unwrap();
        pool.adopt(&dest).unwrap();
    }

    /// An allocation whose path was discarded and allocated again while it
    /// was materializing leaves the new allocation alone when it fails or
    /// finishes: its cleanup, its slot restore and its final mark all find a
    /// record that is not its own.
    #[test]
    fn a_superseded_allocation_leaves_the_new_one_alone() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let template = source_repo(&rd);
        let commit = head_commit(&template);

        // The new allocation, at the path the superseded one held.
        let dest = tmp.path().join("contested");
        allocate(&rd, &dest, &commit).unwrap();
        std::fs::write(dest.join("work.txt"), "new owner's").unwrap();
        let record = record_bytes(&rd, &dest);
        let stale = "superseded-token";

        remove_failed_allocation(&rd, &dest, stale);
        let err = finish_allocation_record(&rd, &dest, Some(stale)).unwrap_err();
        assert!(err.to_string().contains("another allocation"), "{err}");
        // A recycled-slot materialization that fails, then tries to put
        // `dest` back into `clones/`.
        materialize_allocation(
            &template,
            &rd,
            &dest,
            "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
            stale,
            &AllocationClaim::RecycledSlot,
            None,
        )
        .expect_err("a bogus sha does not materialize");

        assert_eq!(
            std::fs::read_to_string(dest.join("work.txt")).unwrap(),
            "new owner's"
        );
        assert_eq!(count_slots(&rd), 0, "the new clone was not recycled");
        assert_eq!(
            record_bytes(&rd, &dest),
            record,
            "the new record is untouched"
        );
        RepoPool::open(&rd).adopt(&dest).unwrap();
    }

    /// A lexical collision cannot authorize discard.
    #[test]
    fn discard_removes_the_path_the_record_names() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let commit = head_commit(&source_repo(&rd));

        let real = tmp.path().join("real");
        std::fs::create_dir_all(real.join("sub")).unwrap();
        std::os::unix::fs::symlink(real.join("sub"), tmp.path().join("link")).unwrap();
        // On disk `link/../x` is `real/x`; lexically it is `x`.
        let spelled = tmp.path().join("link").join("..").join("x");
        allocate(&rd, &spelled, &commit).unwrap();
        assert!(real.join("x").join(".git").exists());

        let lexical = tmp.path().join("x");
        std::fs::create_dir(&lexical).unwrap();
        std::fs::write(lexical.join("keep.txt"), "not the pool's").unwrap();

        assert!(RepoPool::open(&rd).discard(&lexical).is_err());
        RepoPool::open(&rd).discard(&spelled).unwrap();
        assert!(!real.join("x").exists(), "the clone is gone");
        assert_eq!(
            std::fs::read_to_string(lexical.join("keep.txt")).unwrap(),
            "not the pool's"
        );
    }

    /// An allocation killed after reserving its destination but before
    /// cloning into it leaves an empty directory under an unfinished record.
    /// `adopt` reports that as unfinished, not as "not a git repo", so the
    /// caller discards it and allocates again.
    #[test]
    fn adopt_reports_an_empty_reserved_destination_as_unfinished() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let commit = head_commit(&source_repo(&rd));
        let pool = RepoPool::open(&rd);

        let dest = tmp.path().join("reserved");
        let session = Session {
            state_dir: tmp.path(),
            id: "Alice",
        };
        {
            let _lock = PoolLock::acquire(&rd).unwrap();
            reserve_destination(&rd, &dest, commit.as_str(), "killed", Some(session)).unwrap();
        }
        let outstanding = list_ownership(tmp.path(), "Alice").unwrap();
        assert_eq!(outstanding.len(), 1);
        assert_eq!(outstanding[0].dest, dest);

        let err = pool.adopt(&dest).unwrap_err();
        assert!(
            matches!(&err, CloneError::UnfinishedAllocation { path } if *path == dest),
            "{err:?}"
        );
        pool.discard(&dest).unwrap();
        allocate(&rd, &dest, &commit).unwrap();
        assert!(list_ownership(tmp.path(), "Alice").unwrap().is_empty());
        pool.adopt(&dest).unwrap();
    }

    /// `discard` refuses a path the pool holds no record for, and leaves it
    /// alone.
    #[test]
    fn discard_refuses_a_path_with_no_record() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);

        let dest = tmp.path().join("mine");
        std::fs::create_dir(&dest).unwrap();
        std::fs::write(dest.join("keep.txt"), "precious").unwrap();

        let err = RepoPool::open(&rd).discard(&dest).unwrap_err();
        match err {
            CloneError::Other(e) => assert_eq!(e.kind(), io::ErrorKind::NotFound),
            other => panic!("expected NotFound, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(dest.join("keep.txt")).unwrap(),
            "precious"
        );
    }

    /// A record reserves a path that is gone even when the process that
    /// allocated it has exited, since another may have adopted the clone:
    /// allocating there is refused, leaving the record as it was, until the
    /// path is given up with `discard`.
    #[test]
    fn allocate_refuses_a_dead_processs_record_until_it_is_discarded() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let commit = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("orphaned");
        let dead = dead_pid();
        write_record_with_pid(&rd, &dest, "stale", dead);
        let record = record_bytes(&rd, &dest);

        match allocate(&rd, &dest, &commit) {
            Err(CloneError::DestinationAllocated { path, pid }) => {
                assert_eq!(path, dest);
                assert_eq!(pid, dead, "names the process that allocated it");
            }
            other => panic!("expected DestinationAllocated, got {other:?}"),
        }
        assert!(!dest.exists(), "a refused allocation creates nothing");
        assert_eq!(record_bytes(&rd, &dest), record);

        RepoPool::open(&rd).discard(&dest).unwrap();
        allocate(&rd, &dest, &commit).unwrap();
        assert_eq!(head_commit(&dest), commit);
        let record = read_allocation_record(&allocation_record_path(&rd, &dest)).unwrap();
        assert_eq!(record.pid, std::process::id());
        assert_eq!(record.base_commit, commit.as_str());
        assert!(record.finished);
    }

    /// Allocation makes the destination's missing parent directories, on the
    /// recycled-slot path as `git clone` does on the fresh-clone path.
    #[test]
    fn allocate_creates_missing_parent_directories() {
        for recycled in [false, true] {
            let tmp = tempfile::TempDir::new().unwrap();
            let source = create_source_repo(tmp.path());
            let rd = setup_repo(tmp.path(), "repo", &source);
            let commit = head_commit(&source_repo(&rd));
            if recycled {
                seed_recycled_slot(tmp.path(), &rd);
            }

            let dest = tmp.path().join("a").join("b").join("clone");
            allocate(&rd, &dest, &commit).unwrap();
            assert_eq!(head_commit(&dest), commit, "recycled={recycled}");
            assert_eq!(count_slots(&rd), 0, "recycled={recycled}");
        }
    }

    /// A failed allocation removes the directory it made and its record, on
    /// both paths, so the path can be allocated again.
    #[test]
    fn a_failed_allocation_removes_only_what_it_made() {
        for recycled in [false, true] {
            let tmp = tempfile::TempDir::new().unwrap();
            let source = create_source_repo(tmp.path());
            let rd = setup_repo(tmp.path(), "repo", &source);
            let commit = head_commit(&source_repo(&rd));
            if recycled {
                seed_recycled_slot(tmp.path(), &rd);
            }

            let dest = tmp.path().join("doomed");
            let bogus = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
            allocate(&rd, &dest, bogus).expect_err("allocate should fail on a bogus sha");
            assert!(!dest.exists(), "recycled={recycled}");
            assert!(
                !allocation_record_path(&rd, &dest).exists(),
                "recycled={recycled}"
            );

            assert_eq!(
                count_slots(&rd),
                usize::from(recycled),
                "recycled={recycled}: the claimed slot goes back to the pool"
            );

            allocate(&rd, &dest, &commit).unwrap();
            assert_eq!(head_commit(&dest), commit, "recycled={recycled}");
        }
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
    fn reclaim_in_reclaims_a_dead_processs_allocation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "myrepo", &source);
        let commit = head_commit(&source_repo(&rd));

        // Materialize a clone that we'll pretend a dead process owned.
        let dest = tmp.path().join("orphan");
        clone_local(&source_repo(&rd), &dest).unwrap();
        let dead = dead_pid();
        write_record_with_pid(&rd, &dest, &commit, dead);

        let count = reclaim_in(&rd, tmp.path()).unwrap();
        assert_eq!(count, 1);
        assert!(!dest.exists(), "clone must be renamed back into the pool");
        assert_eq!(count_records(&allocated_dir(&rd)), 0);
        // Exactly one slot showed up in `<repo_dir>/clones/`.
        assert_eq!(count_slots(&rd), 1);
    }

    #[test]
    fn reclaim_in_strips_local_retained_refs_before_reallocation() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let repo = RepoPool::open(&rd);
        let mirror = source_repo(&rd);
        let base = head_commit(&mirror);
        let scope = tmp.path().join("job");
        let dest = scope.join("clone");
        let clone = repo.allocate(&dest, &base).unwrap();
        assert!(repo.retain_borrowed("job", &base).unwrap());
        repo.record_merged(&base).unwrap();
        let retained =
            |dir: &Path| list_refs(dir, "%(refname) %(objectname)", "refs/retained").unwrap();
        let before = retained(&mirror);
        assert_eq!(before.len(), 2);

        run_git(
            clone.path(),
            &["update-ref", "refs/retained/job/old", "HEAD"],
        )
        .unwrap();
        fs::write(dest.join(".git/info/exclude"), "/cache\n").unwrap();
        fs::write(dest.join("cache"), "warm").unwrap();
        fs::write(dest.join("README.md"), "dirty").unwrap();
        drop(clone);

        assert_eq!(repo.reclaim_in(&scope).unwrap(), 1);
        assert_eq!(repo.recycled_slot_count().unwrap(), 1);
        let next = repo.allocate(&tmp.path().join("next"), &base).unwrap();
        assert_eq!(
            fs::read_to_string(next.path().join("cache")).unwrap(),
            "warm"
        );
        assert!(next.is_clean().unwrap());
        assert_eq!(retained(&mirror), before);
        assert!(retained(next.path()).is_empty());
        next.release().unwrap();
    }

    #[test]
    fn retained_ref_cleanup_failure_never_publishes_a_slot() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "repo", &source);
        let repo = RepoPool::open(&rd);
        let base = head_commit(&source_repo(&rd));
        let dest = tmp.path().join("clone");
        let clone = repo.allocate(&dest, &base).unwrap();
        run_git(&dest, &["update-ref", "refs/retained/job/old", "HEAD"]).unwrap();
        // Block deletion after reset and clean have already changed the clone.
        fs::write(dest.join("scratch"), "temporary").unwrap();
        fs::write(dest.join(".git/refs/retained/job/old.lock"), "").unwrap();

        assert!(clone.release().is_err());
        assert!(!dest.join("scratch").exists());
        assert_eq!(repo.recycled_slot_count().unwrap(), 0);
        drop(repo.adopt(&dest).unwrap());

        assert_eq!(repo.reclaim_in(&dest).unwrap(), 1);
        assert!(!dest.exists());
        assert_eq!(repo.recycled_slot_count().unwrap(), 0);
        repo.allocate(&dest, &base).unwrap().release().unwrap();
    }

    #[test]
    fn reclaim_in_force_cleans_dirty_clone() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "myrepo", &source);
        let commit = head_commit(&source_repo(&rd));

        let dest = tmp.path().join("dirty-orphan");
        clone_local(&source_repo(&rd), &dest).unwrap();

        // Seed an uncommitted modification + an untracked file. A
        // plain `release` would refuse to reclaim this clone — the
        // point of this test is that `reclaim_in` does.
        std::fs::write(dest.join("README.md"), "modified").unwrap();
        std::fs::write(dest.join("scratch.bin"), "junk").unwrap();
        git_command()
            .args(["add", "README.md"])
            .current_dir(&dest)
            .output()
            .unwrap();

        write_record_with_pid(&rd, &dest, &commit, dead_pid());

        let count = reclaim_in(&rd, tmp.path()).unwrap();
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

    /// Whether the process that allocated a clone lives makes no difference:
    /// a live allocation and three a dead process left are all reclaimed.
    #[test]
    fn reclaim_in_ignores_whether_the_allocating_process_lives() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "myrepo", &source);
        let commit = head_commit(&source_repo(&rd));

        // Live allocation through the real API.
        let live = tmp.path().join("live");
        allocate(&rd, &live, &commit).unwrap();

        // Three hand-crafted records a dead process left.
        for i in 0..3 {
            let dest = tmp.path().join(format!("orphan-{i}"));
            clone_local(&source_repo(&rd), &dest).unwrap();
            write_record_with_pid(&rd, &dest, &commit, dead_pid());
        }

        let count = reclaim_in(&rd, tmp.path()).unwrap();
        assert_eq!(count, 4);
        assert!(!live.exists());
        assert_eq!(count_records(&allocated_dir(&rd)), 0);
        assert_eq!(count_slots(&rd), 4);
    }

    /// The scope filter is the whole point of the API: a clone whose
    /// destination lies *outside* the scope must be left untouched —
    /// record intact, directory intact — so a reclaim sweep of one
    /// subtree can't clobber another subtree's clones (e.g. an in-flight
    /// workflow whose OS process died but whose logical run lives on).
    #[test]
    fn reclaim_in_skips_out_of_scope_clones() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "myrepo", &source);
        let commit = head_commit(&source_repo(&rd));

        // Two clones in sibling subtrees.
        let in_scope = tmp.path().join("scope-a/clone");
        let out_scope = tmp.path().join("scope-b/clone");
        for dest in [&in_scope, &out_scope] {
            std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
            clone_local(&source_repo(&rd), dest).unwrap();
            write_record_with_pid(&rd, dest, &commit, dead_pid());
        }
        assert_eq!(count_records(&allocated_dir(&rd)), 2);

        // Reclaim only scope-a.
        let count = reclaim_in(&rd, &tmp.path().join("scope-a")).unwrap();
        assert_eq!(count, 1, "only the in-scope clone is processed");

        // In-scope clone reclaimed: directory gone, record dropped.
        assert!(!in_scope.exists());
        // Out-of-scope clone fully preserved: directory and record both
        // intact.
        assert!(out_scope.exists(), "out-of-scope clone must survive");
        assert_eq!(
            count_records(&allocated_dir(&rd)),
            1,
            "out-of-scope record must survive"
        );
        assert_eq!(count_slots(&rd), 1, "only the in-scope clone recycled");
    }

    #[test]
    fn reclaim_in_with_no_records_dir_is_ok() {
        let tmp = tempfile::TempDir::new().unwrap();
        let rd = tmp.path().join("myrepo");
        std::fs::create_dir_all(&rd).unwrap();
        let count = reclaim_in(&rd, tmp.path()).unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn reclaim_in_handles_vanished_clone_dest() {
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

        let count = reclaim_in(&rd, tmp.path()).unwrap();
        assert_eq!(count, 1);
        assert_eq!(count_records(&allocated_dir(&rd)), 0);
    }

    #[test]
    fn reclaim_in_errors_on_schema_mismatch() {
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

        let err = reclaim_in(&rd, tmp.path()).unwrap_err();
        assert!(
            err.to_string().contains("schema_version"),
            "expected schema_version error, got: {err}",
        );
    }

    /// A half-materialized `dest` (created but not a valid git tree —
    /// e.g. the owning process crashed mid-`clone_local`) must be
    /// force-removed by `reclaim_in` rather than failing the pass.
    /// Without this, a crashed allocate that pre-wrote its record would
    /// leak the `dest` directory permanently.
    #[test]
    fn reclaim_in_force_removes_half_materialized_dest() {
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

        let count = reclaim_in(&rd, tmp.path()).unwrap();
        assert_eq!(count, 1);
        assert!(!half.exists(), "half-materialized dest must be removed");
        assert_eq!(count_records(&allocated_dir(&rd)), 0);
        // No slot was produced — the half-formed clone couldn't be recycled.
        assert_eq!(count_slots(&rd), 0);
    }

    /// A finished record whose directory has no `.git` of its own is
    /// removed without running git there: inside another repository, git
    /// would find and reset that one instead.
    #[test]
    fn reclaim_in_leaves_an_enclosing_repository_alone() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = setup_repo(tmp.path(), "myrepo", &source);
        let commit = head_commit(&source_repo(&rd));

        let outer = tmp.path().join("outer");
        clone_local(&source_repo(&rd), &outer).unwrap();
        std::fs::write(outer.join("README.md"), "uncommitted\n").unwrap();
        let dest = outer.join("not-a-clone");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("placeholder"), "x").unwrap();
        write_record_with_pid(&rd, &dest, &commit, dead_pid());

        assert_eq!(reclaim_in(&rd, &dest).unwrap(), 1);
        assert!(!dest.exists(), "the non-clone is removed");
        assert_eq!(count_slots(&rd), 0, "and not recycled");
        assert_eq!(
            std::fs::read_to_string(outer.join("README.md")).unwrap(),
            "uncommitted\n",
            "the enclosing repository keeps its uncommitted change"
        );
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
        // Regression guard: `reclaim_in` takes the same pool lock as
        // `allocate` / `release`. A reclaim pass that interleaves with a
        // real allocation outside its scope must still leave the pool in
        // a consistent state.
        use std::sync::Arc;
        use std::thread;

        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let rd = Arc::new(setup_repo(tmp.path(), "myrepo", &source));
        let commit = Arc::new(head_commit(&source_repo(&rd)));

        let n: u32 = 4;
        // Pre-seed N records a dead process left.
        let scope = tmp.path().join("orphans");
        for i in 0..n {
            let d = scope.join(format!("orph-{i}"));
            std::fs::create_dir_all(&scope).unwrap();
            clone_local(&source_repo(&rd), &d).unwrap();
            write_record_with_pid(&rd, &d, commit.as_str(), dead_pid());
        }

        let rd_reclaim = Arc::clone(&rd);
        let reclaim_handle = thread::spawn(move || reclaim_in(&rd_reclaim, &scope));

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

    /// `allocate` by branch name must resolve the branch against origin
    /// without the pool lock: that resolution is origin network I/O
    /// (`resolve_input_to_sha`'s ls-remote and, on a miss, its sha-direct
    /// fetch), and the pool lock serializes every allocation in the pool, so
    /// holding it across that round-trip would stall them all on one.
    ///
    /// Advance origin past the mirror's tip so resolution has to fetch, arm a
    /// [`PackGate`] on origin so that fetch parks, allocate in a worker thread,
    /// and take the pool lock from the test thread while the fetch is parked.
    /// If resolution held the lock, the test thread could never take it.
    /// Nothing here depends on timing, so load cannot change the outcome.
    #[test]
    fn allocate_by_branch_resolves_without_the_pool_lock() {
        run_isolated(
            "tests::allocate_by_branch_resolves_without_the_pool_lock",
            || {
                use std::sync::Arc;
                use std::thread;

                let tmp = tempfile::TempDir::new().unwrap();
                let source = create_source_repo(tmp.path());
                let rd = Arc::new(init_mirror(tmp.path(), "repo", &source));
                let branch = source_default_branch(&source);

                // Advance origin by a commit so the mirror's tip is stale and
                // resolution must fetch the new commit: the fetch the gate
                // parks.
                let work = tmp.path().join("source-work");
                fs::write(work.join("advance.txt"), "advance").unwrap();
                run_git(&work, &["add", "."]).unwrap();
                run_git(&work, &["commit", "--no-verify", "-m", "advance"]).unwrap();
                run_git(&work, &["push"]).unwrap();
                let new_commit = head_commit(&work);

                // `source` is bare, so it is its own git dir.
                let gate = PackGate::arm(tmp.path(), &source);

                let rd_worker = Arc::clone(&rd);
                let dest = tmp.path().join("alloc");
                let dest_worker = dest.clone();
                let worker =
                    thread::spawn(move || allocate(&rd_worker, &dest_worker, branch.as_str()));

                let parked = gate.wait_parked(1, LOCK_SCOPE_PARK_LIMIT, || worker.is_finished());
                assert_eq!(parked, 1, "allocate never reached its fetch from origin");
                assert!(
                    pool_lock_taken_within(&rd, LOCK_SCOPE_PROBE_LIMIT),
                    "the pool lock stayed held while allocate's fetch from origin \
                     was parked. Resolving the branch must run lock-free.",
                );
                gate.release();

                worker.join().unwrap().unwrap();
                assert_eq!(
                    head_commit(&dest),
                    new_commit,
                    "allocate must check out the resolved origin tip",
                );
            },
        );
    }

    /// Regression: `allocate` must release the pool lock *before* its
    /// slow finishing phase (`prepare_clone`'s fetch / reset / clean on a
    /// recycled slot, or `clone_local` + reset on a fresh clone). Two
    /// concurrent `allocate` calls should therefore be able to overlap
    /// in their finishing phases — only the brief lock-protected claim
    /// section serializes.
    ///
    /// We prove that by:
    ///
    /// 1. Pre-seeding several recycled slots, then advancing origin past
    ///    them while leaving the template behind. Each `allocate` then
    ///    misses the retain fast path, resolves the commit from origin into
    ///    the template, and reaches `prepare_clone`'s fetch from the
    ///    template.
    /// 2. Arming a [`PackGate`] on the template, so each of those fetches
    ///    parks inside `prepare_clone` until the test lets it go.
    /// 3. Spawning N parallel allocators. Once one is parked, the test
    ///    thread takes the pool lock. It then waits until all N are parked
    ///    and takes the lock again.
    ///
    /// If `allocate` held the lock through finishing, the first allocator
    /// would park while holding it and the rest would wait on the lock.
    /// The test thread could not take the lock, and no more than one
    /// allocator could ever be parked. Nothing here depends on timing, so load cannot
    /// change the outcome.
    #[test]
    fn allocate_drops_lock_before_prepare_clone_phase() {
        run_isolated(
            "tests::allocate_drops_lock_before_prepare_clone_phase",
            || {
                use std::sync::Arc;
                use std::thread;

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

                // Advance origin, not the template, by one commit. The
                // template must not have `new_commit`: if it did, allocate
                // would take the retain fast path (a fetch of the commit
                // straight from the template) and never reach
                // prepare_clone. Without it, each allocate first lands the
                // commit in the template from origin, which the gate lets
                // through, then has prepare_clone fetch it from the template
                // into the recycled slot. That second fetch is what the gate
                // parks.
                let work = tmp.path().join("source-work");
                fs::write(work.join("c5_marker.txt"), "marker").unwrap();
                run_git(&work, &["add", "."]).unwrap();
                run_git(&work, &["commit", "--no-verify", "-m", "advance"]).unwrap();
                run_git(&work, &["push"]).unwrap();
                let new_commit = Arc::new(head_commit(&work));
                assert!(
                    !has_commit(&template, new_commit.as_str()).unwrap(),
                    "fixture: the template must not have the new commit yet",
                );

                let gate = PackGate::arm(tmp.path(), &template.join(".git"));

                let mut handles = Vec::with_capacity(n);
                for i in 0..n {
                    let rd_i = Arc::clone(&rd);
                    let sha_i = Arc::clone(&new_commit);
                    let dest_i = tmp.path().join(format!("alloc-{i}"));
                    handles.push(thread::spawn(move || {
                        allocate(&rd_i, &dest_i, sha_i.as_str())
                    }));
                }

                let gave_up = || handles.iter().any(|h| h.is_finished());
                // One call parked in its finishing phase while the others
                // may still be claiming. If allocate held the lock through
                // finishing, the parked call would hold it now, so this is
                // where a regression fails, after the probe limit.
                let parked = gate.wait_parked(1, LOCK_SCOPE_PARK_LIMIT, gave_up);
                assert!(
                    parked >= 1,
                    "no allocate call reached prepare_clone's template fetch",
                );
                assert!(
                    pool_lock_taken_within(&rd, LOCK_SCOPE_PROBE_LIMIT),
                    "the pool lock stayed held while an allocate call was parked \
                     in prepare_clone's template fetch. allocate must drop the \
                     lock before prepare_clone."
                );
                // Every call in its finishing phase at once: only possible if
                // none of them holds the lock there.
                let parked = gate.wait_parked(n, LOCK_SCOPE_PARK_LIMIT, gave_up);
                assert_eq!(
                    parked, n,
                    "only {parked} of {n} concurrent allocate calls reached \
                     prepare_clone's template fetch together. allocate must drop \
                     the pool lock before prepare_clone, so every call can be in \
                     its finishing phase at once."
                );
                assert!(
                    pool_lock_taken_within(&rd, LOCK_SCOPE_PROBE_LIMIT),
                    "the pool lock stayed held while all {n} allocate calls were \
                     parked in prepare_clone's template fetch. allocate must drop \
                     the lock before prepare_clone."
                );
                gate.release();

                for h in handles {
                    h.join().unwrap().unwrap();
                }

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
            },
        );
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
    /// 1. Advancing the template past the clone's commit, so `reuse_at`
    ///    has to fetch from the template.
    /// 2. Arming a [`PackGate`] on the template, so that fetch parks until
    ///    the test lets it go.
    /// 3. Running `reuse_at` in a worker thread, waiting until its fetch is
    ///    parked, then taking the pool lock from the test thread while it
    ///    is still parked.
    ///
    /// If `reuse_at` held the lock across its fetch, the lock would stay
    /// held for as long as the fetch is parked, and the test thread could
    /// never take it. Nothing here depends on timing, so load cannot change
    /// the outcome.
    #[test]
    fn reuse_at_drops_lock_before_fetch_phase() {
        run_isolated("tests::reuse_at_drops_lock_before_fetch_phase", || {
            use std::sync::Arc;
            use std::thread;

            let tmp = tempfile::TempDir::new().unwrap();
            let source = create_source_repo(tmp.path());
            let rd = Arc::new(setup_repo(tmp.path(), "repo", &source));
            let template = source_repo(&rd);

            // Allocate a live clone at the template's current HEAD.
            let base = head_commit(&template);
            let clone_dir = tmp.path().join("live-clone");
            allocate(&rd, &clone_dir, base.as_str()).unwrap();

            // Advance the template by a commit so `reuse_at` must fetch the
            // new commit — the fetch the gate parks.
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

            // A non-bare template keeps its git dir under `<template>/.git`.
            let gate = PackGate::arm(tmp.path(), &template.join(".git"));

            let rd_worker = Arc::clone(&rd);
            let sha_worker = Arc::clone(&new_commit);
            let clone_worker = clone_dir.clone();
            let worker =
                thread::spawn(move || reuse_at(&clone_worker, &rd_worker, sha_worker.as_str()));

            let parked = gate.wait_parked(1, LOCK_SCOPE_PARK_LIMIT, || worker.is_finished());
            assert_eq!(
                parked, 1,
                "reuse_at never reached its fetch from the template",
            );
            assert!(
                pool_lock_taken_within(&rd, LOCK_SCOPE_PROBE_LIMIT),
                "the pool lock stayed held while reuse_at's fetch from the \
                 template was parked. The fetch must run lock-free.",
            );
            gate.release();

            worker.join().unwrap().unwrap();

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
        // The allocation's own record, so the restore gets as far as `clones/`.
        write_allocation_record(&repo_dir, &dest, "8f2e0f2", "test-token", Owner::Anonymous)
            .unwrap();
        bind_directory(&repo_dir, &dest, DirectoryId::read(&dest).unwrap()).unwrap();

        let err = materialize_allocation(
            &source_repo(&repo_dir),
            &repo_dir,
            &dest,
            "8f2e0f2",
            "test-token",
            &AllocationClaim::RecycledSlot,
            None,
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

    #[test]
    fn ownership_list_on_unknown_session_creates_no_file() {
        let tmp = tempfile::TempDir::new().unwrap();
        assert!(list_ownership(tmp.path(), "never-seen").unwrap().is_empty());
        assert!(!tmp.path().join("never-seen.json").exists());
    }

    #[test]
    fn ownership_rejects_invalid_session_id() {
        for id in ["", "../escape", "a/b", "-option", "a b"] {
            assert!(validate_session_id(id).is_err());
        }
    }

    #[test]
    fn ownership_index_without_reservation_is_pruned() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let repo = root.join("repo");
        let dest = root.join("dest");
        std::fs::create_dir(&repo).unwrap();
        std::fs::create_dir(&dest).unwrap();
        let session = Session {
            state_dir: root,
            id: "Alice",
        };
        session
            .publish(&repo, &dest, "base", "interrupted")
            .unwrap();
        assert!(list_ownership(root, "Alice").unwrap().is_empty());
        assert!(session.read().unwrap().is_empty());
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

    /// A relative local path is made absolute; absolute paths and every
    /// URL form git reads as remote are kept as given.
    #[test]
    fn absolute_source_makes_only_relative_local_paths_absolute() {
        let cwd = std::env::current_dir().unwrap();
        let abs = |p: &str| cwd.join(p).into_os_string().into_string().unwrap();
        for path in ["up.git", "../up.git", "dir/up.git", "dir/with:colon"] {
            assert_eq!(absolute_source(path), abs(path), "{path} is a path");
        }
        for kept in [
            "/srv/up.git",
            "https://example.com/up.git",
            "file:///srv/up.git",
            "git@example.com:up.git",
            "example.com:dir/up.git",
            "ext::ssh example.com up.git",
        ] {
            assert_eq!(absolute_source(kept), kept, "{kept} is kept");
        }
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

        let seen = git_command()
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

        // A dead owner: its lock is gone and its directory stays. The lock
        // is released with `LOCK_UN` before the handle closes, because a
        // `flock` lock belongs to the open file description: a `git` child
        // another test forks while the handle is open holds a descriptor
        // for it until that child execs, so closing the handle alone can
        // leave the lock held past this line. `LOCK_UN` releases it through
        // any descriptor.
        let (kept, owner) = live.into_parts();
        // SAFETY: flock on a file descriptor this test owns.
        let unlocked = unsafe { libc::flock(owner.as_raw_fd(), libc::LOCK_UN) };
        assert_eq!(unlocked, 0, "{}", io::Error::last_os_error());
        drop(owner);
        sweep_stale_quarantines(&root);
        assert!(!kept.exists(), "a dead owner's quarantine is swept");
    }
}
