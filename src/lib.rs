//! Reusable git clone pool: allocate, release, and validate session clones.
//!
//! Manages a pool of recycled git clones stored as numbered slots under a
//! per-repo directory. The pool is commit-addressed: allocation requires a
//! base commit ID, and validation checks for specific commit IDs.

use std::fs::File;
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;

/// RAII exclusive lock on a recycled-clones directory.
///
/// Acquired by [`allocate`], [`release`], and [`clean_clones`] to serialize
/// their scan-and-rename work against concurrent callers in other processes.
/// Uses `flock(2)` advisory locking — same-host only, not NFS-safe. The lock
/// is released automatically on drop (including on process death, since it's
/// tied to the underlying file descriptor).
struct PoolLock {
    _file: File,
}

impl PoolLock {
    /// Acquire an exclusive lock on `pool_clones_dir`. Blocks until the lock
    /// is available. Creates the directory and `.lock` file if needed.
    fn acquire(pool_clones_dir: &Path) -> io::Result<Self> {
        std::fs::create_dir_all(pool_clones_dir)?;
        let lock_path = pool_clones_dir.join(".lock");
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        // SAFETY: `file` owns the fd for the call's duration.
        let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if ret != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self { _file: file })
    }
}

fn run_git(dir: &Path, args: &[&str]) -> io::Result<()> {
    let output = Command::new("git").args(args).current_dir(dir).output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "git {:?} in {} failed: {}",
            args,
            dir.display(),
            stderr
        )));
    }
    Ok(())
}

fn git_output(dir: &Path, args: &[&str]) -> io::Result<String> {
    let output = Command::new("git").args(args).current_dir(dir).output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "git {:?} in {} failed: {}",
            args,
            dir.display(),
            stderr
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Check if a git working tree has uncommitted changes.
pub fn is_clean(dir: &Path) -> io::Result<bool> {
    let output = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(dir)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!("git status failed: {}", stderr)));
    }
    Ok(output.stdout.is_empty())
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
pub fn has_commit(dir: &Path, commit: &str) -> io::Result<bool> {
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
    Err(io::Error::other(format!(
        "git cat-file -e {commit} in {} failed: status={:?} stderr={}",
        dir.display(),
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
/// 2. If local resolution fails, `git fetch origin <refspec>` is attempted.
///    This refreshes moving refs (branches, tags) from the upstream.
/// 3. After a successful fetch, local rev-parse is retried — the fetch updates
///    `FETCH_HEAD`, but individual branch refs may or may not be advanced
///    depending on the fetch refspec. We rely on a second local rev-parse
///    rather than `FETCH_HEAD` so that the logic is uniform.
/// 4. If both attempts fail, returns `Err` with a message that mentions the
///    ref name, the repo path, and whether the fetch was attempted and what
///    happened.
///
/// **Staleness note:** for repos with an origin, local refs may be behind the
/// upstream tip. If freshness is required, callers should pre-fetch or use
/// [`ensure_branch`] / [`ensure_pool_branch`] which explicitly refresh before
/// delegating to this function.
///
/// Failure modes:
/// - Ref doesn't exist locally *and* origin isn't configured (local-only repo)
///   → clear error mentioning both attempts.
/// - Ref doesn't exist locally *and* doesn't exist on origin → clear error
///   mentioning both attempts.
/// - Network / origin error → clear error with context.
pub fn resolve_commit(dir: &Path, refspec: &str) -> io::Result<String> {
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

    // Step 2: local resolution failed — attempt a fetch from origin.  This is
    // best-effort: local-only repos (no origin configured) or offline
    // environments will see the fetch fail, which is fine — we fall through to
    // a clear error rather than propagating the fetch failure directly.
    let fetch_attempted = git_output(dir, &["fetch", "origin", refspec]).is_ok();

    // Step 3: retry local resolution.  The fetch (if it succeeded) updates
    // FETCH_HEAD and remote tracking refs (e.g. refs/remotes/origin/<branch>)
    // but does not automatically create a local branch.  We try both the
    // original refspec and FETCH_HEAD so that branch refs that only exist
    // upstream are also resolved correctly after a successful fetch.
    if fetch_attempted {
        if let Ok(sha) = git_output(
            dir,
            &["rev-parse", "--verify", &format!("{refspec}^{{commit}}")],
        ) {
            return Ok(sha);
        }
        // Fallback: resolve through FETCH_HEAD — the exact SHA the upstream
        // reported for this ref.
        if let Ok(sha) = git_output(dir, &["rev-parse", "--verify", "FETCH_HEAD^{commit}"]) {
            return Ok(sha);
        }
    }

    // Both attempts failed.  Emit a diagnostic that names the ref, the repo,
    // and which steps were tried so the caller can diagnose the root cause.
    Err(io::Error::other(format!(
        "cannot resolve ref '{refspec}' in {} (tried local rev-parse; \
         fetch from origin {}). Make sure the ref exists locally or on the \
         configured origin remote.",
        dir.display(),
        if fetch_attempted {
            "succeeded but ref still not found"
        } else {
            "failed (no origin remote, or origin is unreachable)"
        },
    )))
}

/// Reset a clone to a clean state at a specific commit, then clean untracked files.
pub fn reset_to(dir: &Path, commit: &str) -> io::Result<()> {
    run_git(dir, &["checkout", "--detach", commit])?;
    run_git(dir, &["reset", "--hard", commit])?;
    run_git(dir, &["clean", "-fdx"])?;
    Ok(())
}

/// Local clone from `source` to `dest`.
pub fn clone_local(source: &Path, dest: &Path) -> io::Result<()> {
    let output = Command::new("git")
        .args(["clone"])
        .arg(source)
        .arg(dest)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!("git clone failed: {}", stderr)));
    }
    Ok(())
}

/// Create a shallow clone (depth=1) from `source` to `dest`.
///
/// `source` is a string so it accepts both local paths and URLs like
/// `https://github.com/foo/bar.git`. If `branch` is provided, only that
/// branch is cloned.
pub fn shallow_clone(source: &str, dest: &Path, branch: Option<&str>) -> io::Result<()> {
    let mut cmd = Command::new("git");
    cmd.args(["clone", "--depth", "1"]);
    if let Some(b) = branch {
        cmd.args(["--branch", b]);
    }
    let output = cmd.arg(source).arg(dest).output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!("git clone failed: {}", stderr)));
    }
    Ok(())
}

/// Ensure an existing template contains `branch`, fetching from `origin` if
/// missing. Returns the resolved commit SHA for the branch.
///
/// The template must already exist. For first-time template creation use
/// `ensure_pool_branch`.
///
/// **Guarantees presence, not currency.** This function only fetches from
/// `origin` when `branch` is *missing locally*. If the branch is already
/// present in the local template but `origin` has advanced, no fetch
/// happens and the returned SHA may be stale relative to the upstream
/// tip. Callers needing a current tip should explicitly refresh before
/// calling (e.g. via `ensure_pool_branch`, which also returns the local
/// resolution but is documented to update an existing template's branch
/// pointer, or by issuing a `git fetch` themselves). See audit finding
/// A2 in `docs/design/error-handling-audit.md` (#143).
pub fn ensure_branch(pool_template: &Path, branch: &str) -> io::Result<String> {
    let check = Command::new("git")
        .args(["rev-parse", "--verify", branch])
        .current_dir(pool_template)
        .output()?;
    if !check.status.success() {
        run_git(pool_template, &["fetch", "--depth", "1", "origin", branch])?;
        run_git(pool_template, &["branch", branch, "FETCH_HEAD"])?;
    }
    resolve_commit(pool_template, branch)
}

/// Ensure the template at `pool_template` exists and has the given branch.
///
/// If the template doesn't exist, shallow-clones from `source_url`. If the
/// branch is missing from an existing template, fetches it. Returns the
/// resolved commit SHA for the branch (or HEAD if `branch` is None).
pub fn ensure_pool_branch(
    pool_template: &Path,
    source_url: &str,
    branch: Option<&str>,
) -> io::Result<String> {
    if !pool_template.exists() {
        shallow_clone(source_url, pool_template, branch)?;
    } else if let Some(b) = branch {
        ensure_branch(pool_template, b)?;
    }
    let refspec = branch.unwrap_or("HEAD");
    resolve_commit(pool_template, refspec)
}

/// Directory holding recycled clones for a repo: `<pool_dir>/<repo>-clones/`.
pub fn clones_dir(pool_dir: &Path, repo_name: &str) -> PathBuf {
    pool_dir.join(format!("{}-clones", repo_name))
}

fn anchor_path(pool_clones_dir: &Path) -> PathBuf {
    pool_clones_dir.join(".anchor")
}

/// Read the pool anchor — a commit that every clone allocated from this
/// pool's template must contain. Used by [`release`] to detect a clone that
/// was misrouted to the wrong pool. Returns `None` if no anchor file exists.
pub fn read_pool_anchor(pool_clones_dir: &Path) -> io::Result<Option<String>> {
    match std::fs::read_to_string(anchor_path(pool_clones_dir)) {
        Ok(s) => Ok(Some(s.trim().to_string())),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Set the pool anchor commit. Creates `pool_clones_dir` if missing.
/// Overwrites any existing anchor.
pub fn write_pool_anchor(pool_clones_dir: &Path, commit: &str) -> io::Result<()> {
    std::fs::create_dir_all(pool_clones_dir)?;
    std::fs::write(anchor_path(pool_clones_dir), commit)
}

/// Allocate a clone that contains `base_commit`, checked out to that commit.
///
/// Tries recycled clones first. If a recycled clone doesn't have the commit,
/// fetches it from `pool_template` (local, fast). Falls back to a fresh clone
/// if no recycled slots exist.
///
/// Holds an exclusive `flock` on `pool_clones_dir` for the duration of the
/// call, so concurrent allocators and releasers on the same pool serialize.
pub fn allocate(
    pool_clones_dir: &Path,
    pool_template: &Path,
    dest: &Path,
    base_commit: &str,
) -> io::Result<()> {
    let _lock = PoolLock::acquire(pool_clones_dir)?;
    if read_pool_anchor(pool_clones_dir)?.is_none() {
        let head = resolve_commit(pool_template, "HEAD")?;
        write_pool_anchor(pool_clones_dir, &head)?;
    }
    if let Some(slot_path) = take_free_slot(pool_clones_dir, base_commit)? {
        std::fs::rename(&slot_path, dest)?;
        if let Err(e) = prepare_clone(dest, pool_template, base_commit) {
            // Clean up so next attempt doesn't find a stale dir
            let _ = std::fs::remove_dir_all(dest);
            return Err(e);
        }
        return Ok(());
    }
    // Check the bare retain repo for the requested commit before falling back
    // to a fresh template clone. This handles the AskManager yield path: after
    // a yield, the WIP commit lives in `.retained.git` rather than in any slot
    // or the template. Without this check, allocate would fall through to
    // `clone_local + reset_to` which fails with "fatal: reference is not a
    // tree" for a SHA that doesn't exist in the template.
    let retain_repo = pool_clones_dir.join(".retained.git");
    if retain_repo.exists() && has_commit(&retain_repo, base_commit)? {
        // Clone a fresh working tree from the template so `dest` has a full
        // remote-tracking setup, then fetch the retained commit from the bare
        // retain repo into it and check out at `base_commit`.
        clone_local(pool_template, dest)?;
        let retain_repo_str = retain_repo.to_str().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 retain-repo path")
        })?;
        if let Err(e) = (|| -> io::Result<()> {
            // Fetch all retained objects from the bare repo into the clone.
            // Using a wildcard refspec ensures we get all refs in one shot,
            // including the specific SHA we need.
            run_git(
                dest,
                &["fetch", retain_repo_str, "+refs/retained/*:refs/retained/*"],
            )?;
            reset_to(dest, base_commit)
        })() {
            let _ = std::fs::remove_dir_all(dest);
            return Err(e);
        }
        return Ok(());
    }
    // No recycled clones and no retain repo hit — clone fresh from template
    clone_local(pool_template, dest)?;
    if let Err(e) = reset_to(dest, base_commit) {
        let _ = std::fs::remove_dir_all(dest);
        return Err(e);
    }
    Ok(())
}

/// Fetch missing commit and reset. Used after moving a recycled clone to dest.
fn prepare_clone(dest: &Path, pool_template: &Path, base_commit: &str) -> io::Result<()> {
    if !has_commit(dest, base_commit)? {
        let template_str = pool_template
            .to_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 template path"))?;
        run_git(dest, &["fetch", template_str])?;
    }
    reset_to(dest, base_commit)
}

/// Discard all uncommitted changes (tracked + untracked) in place.
/// The clone stays at its current HEAD; only the working-tree deltas are
/// dropped. Useful when abandoning an agent's in-progress work.
pub fn discard_changes(dir: &Path) -> io::Result<()> {
    run_git(dir, &["reset", "--hard", "HEAD"])?;
    run_git(dir, &["clean", "-fdx"])?;
    Ok(())
}

/// Check if a git working tree has uncommitted changes to tracked files.
/// Unlike `is_clean`, this ignores untracked files.
pub fn has_uncommitted_changes(dir: &Path) -> io::Result<bool> {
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

/// Release a repo clone back to the pool for reuse.
///
/// Fails if the clone has uncommitted changes to tracked files. Untracked
/// files are cleaned up automatically. On success, resets and moves to a
/// free slot.
///
/// Holds an exclusive `flock` on `pool_clones_dir` while choosing the slot
/// index and renaming, so concurrent releases get distinct slots.
pub fn release(clone_dir: &Path, pool_clones_dir: &Path) -> io::Result<()> {
    if has_uncommitted_changes(clone_dir)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "clone at {} has uncommitted changes, cannot release",
                clone_dir.display()
            ),
        ));
    }
    if let Some(anchor) = read_pool_anchor(pool_clones_dir)? {
        if !has_commit(clone_dir, &anchor)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "clone at {} does not contain pool anchor commit {} \
                     (likely released to the wrong pool — clone has unrelated history)",
                    clone_dir.display(),
                    anchor
                ),
            ));
        }
    }
    run_git(clone_dir, &["reset", "--hard", "HEAD"])?;
    run_git(clone_dir, &["clean", "-fdx"])?;

    let _lock = PoolLock::acquire(pool_clones_dir)?;
    let slot = next_slot_index(pool_clones_dir)?;
    let dest = pool_clones_dir.join(slot.to_string());
    std::fs::rename(clone_dir, &dest)?;
    Ok(())
}

/// Remove all recycled slots for a named repo in the pool.
///
/// Takes the pool lock for the repo, then removes the entire
/// `<pool_dir>/<name>-clones/` directory (lock file included).
/// Callers must ensure no other processes are mid-op on the same repo;
/// this operation destroys the shared lock file.
pub fn clean_clones(pool_dir: &Path, name: &str) -> io::Result<()> {
    let cd = clones_dir(pool_dir, name);
    if !cd.exists() {
        return Ok(());
    }
    let _lock = PoolLock::acquire(&cd)?;
    std::fs::remove_dir_all(&cd)
}

/// Validate that repo clones are clean and contain expected commits.
///
/// `repos` is a list of (name, expected_commit) pairs. Returns a list of
/// problems. Empty vec means all valid.
pub fn validate_clones(session_dir: &Path, repos: &[(&str, &str)]) -> io::Result<Vec<String>> {
    let mut problems = Vec::new();
    for (name, expected_commit) in repos {
        let clone_dir = session_dir.join(name);
        if !clone_dir.exists() {
            problems.push(format!("repo clone '{}' does not exist", name));
            continue;
        }
        if !is_clean(&clone_dir)? {
            problems.push(format!("repo clone '{}' has uncommitted changes", name));
        }
        if !has_commit(&clone_dir, expected_commit)? {
            problems.push(format!(
                "repo clone '{}' does not contain commit {}",
                name, expected_commit
            ));
        }
    }
    Ok(problems)
}

/// Retain a list of commit SHAs in the pool's bare retain repository.
///
/// The bare retain repo lives at `<pool_clones_dir>/.retained.git/`. It is
/// created with `git init --bare` on first use. Each SHA is pushed into it
/// from `clone_dir` under `refs/retained/<namespace>/<sha>` so the objects
/// survive the clone being released back to the pool. Future iterations can
/// recover these commits via [`allocate`], which checks `.retained.git` before
/// falling back to a template clone.
///
/// `namespace` scopes the retained refs, e.g. `"pr-3"`. This allows
/// [`drop_retained_refs`] to clean up all refs for a given job atomically.
///
/// SHAs that are already present in the retain repo are skipped (idempotent).
/// If a SHA does not exist in `clone_dir`, it is silently skipped rather than
/// failing — this prevents a stale retain list from breaking the release path.
pub fn retain_commits(
    clone_dir: &Path,
    pool_clones_dir: &Path,
    namespace: &str,
    retain_shas: &[String],
) -> io::Result<()> {
    if retain_shas.is_empty() {
        return Ok(());
    }

    let retain_repo = pool_clones_dir.join(".retained.git");
    if !retain_repo.exists() {
        let out = Command::new("git")
            .args(["init", "--bare"])
            .arg(&retain_repo)
            .output()?;
        if !out.status.success() {
            return Err(io::Error::other(format!(
                "git init --bare {:?} failed: {}",
                retain_repo,
                String::from_utf8_lossy(&out.stderr)
            )));
        }
    }

    let retain_repo_str = retain_repo
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 retain-repo path"))?;

    for sha in retain_shas {
        // Skip if already present in the retain repo.
        if has_commit(&retain_repo, sha).unwrap_or(false) {
            continue;
        }
        // Skip if the SHA doesn't exist in the source clone — don't fail the
        // release path on a stale retain list. We use `?` here (rather than
        // `.unwrap_or(false)` as elsewhere) because the retention contract
        // requires that a transient probe failure surfaces: collapsing a
        // fork/exec error or a "not a git repo" outcome into "absent" would
        // silently skip retaining a SHA that may then be GC'd before the
        // next call. Genuine absence (exit 1) still returns `Ok(false)`
        // and is handled by the `continue` below.
        if !has_commit(clone_dir, sha)? {
            continue;
        }
        // Push the commit object from `clone_dir` into the bare retain repo,
        // creating a `refs/retained/<namespace>/<sha>` ref that anchors the
        // object so git's GC can't reclaim it. Push (rather than fetch) is the
        // right direction here: we are the source of truth for this object, and
        // the destination is a write-only archive. `--no-verify` skips any
        // pre-push hooks the user may have set globally.
        let out = Command::new("git")
            .args([
                "push",
                "--no-verify",
                retain_repo_str,
                &format!("{sha}:refs/retained/{namespace}/{sha}"),
            ])
            .current_dir(clone_dir)
            .output()?;
        if !out.status.success() {
            // Non-fatal: log the failure but don't abort the release.
            // The SHAs are best-effort; if the push fails the iteration
            // simply cannot recover that particular commit.
            eprintln!(
                "retain_commits: push of {sha} into {:?} failed (non-fatal): {}",
                retain_repo,
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
    }

    Ok(())
}

/// Remove all retained refs under `refs/retained/<namespace>/` from the pool's
/// bare retain repository.
///
/// This is called at PR-job teardown (Merged / Abandoned / NoChanges) to
/// reclaim objects stored during AskManager yield cycles and to prevent the
/// retain repo from accumulating stale entries across jobs.
///
/// The function is idempotent: if no refs exist for the given namespace (or if
/// `.retained.git` doesn't exist at all), it returns `Ok(())` without error.
pub fn drop_retained_refs(pool_clones_dir: &Path, namespace: &str) -> io::Result<()> {
    let retain_repo = pool_clones_dir.join(".retained.git");
    if !retain_repo.exists() {
        return Ok(());
    }

    // List all refs under refs/retained/<namespace>/ using for-each-ref.
    let prefix = format!("refs/retained/{namespace}/");
    let out = Command::new("git")
        .args(["for-each-ref", "--format=%(refname)", &prefix])
        .current_dir(&retain_repo)
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "git for-each-ref {:?} failed: {}",
            retain_repo,
            String::from_utf8_lossy(&out.stderr)
        )));
    }

    let refs_output = String::from_utf8_lossy(&out.stdout);
    for refname in refs_output.lines() {
        let refname = refname.trim();
        if refname.is_empty() {
            continue;
        }
        // Delete each ref. Non-fatal if already gone (idempotent).
        let del = Command::new("git")
            .args(["update-ref", "-d", refname])
            .current_dir(&retain_repo)
            .output()?;
        if !del.status.success() {
            eprintln!(
                "drop_retained_refs: failed to delete {refname} (non-fatal): {}",
                String::from_utf8_lossy(&del.stderr).trim()
            );
        }
    }

    Ok(())
}

/// Remove only the named subdirectories from a session directory,
/// preserving other contents (files/, traces, etc.).
pub fn remove_clones(session_dir: &Path, repo_names: &[&str]) -> io::Result<()> {
    for name in repo_names {
        let clone_dir = session_dir.join(name);
        if clone_dir.exists() {
            std::fs::remove_dir_all(&clone_dir)?;
        }
    }
    Ok(())
}

/// Set up a session directory with clones from the pool.
///
/// `repos` is a list of (name, pool_template, pool_clones_dir, base_commit) tuples.
pub fn setup_session(session_dir: &Path, repos: &[(&str, &Path, &Path, &str)]) -> io::Result<()> {
    std::fs::create_dir_all(session_dir.join("files"))?;
    for (name, pool_template, cd, base_commit) in repos {
        allocate(cd, pool_template, &session_dir.join(name), base_commit)?;
    }
    Ok(())
}

fn next_slot_index(pool_clones_dir: &Path) -> io::Result<u32> {
    let mut max = 0u32;
    for entry in std::fs::read_dir(pool_clones_dir)? {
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
fn take_free_slot(pool_clones_dir: &Path, preferred_commit: &str) -> io::Result<Option<PathBuf>> {
    if !pool_clones_dir.exists() {
        return Ok(None);
    }
    let mut fallback: Option<PathBuf> = None;
    for entry in std::fs::read_dir(pool_clones_dir)? {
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

#[cfg(test)]
mod tests {
    use super::*;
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

    fn create_template(dir: &Path, source: &Path) -> PathBuf {
        let template = dir.join("template");
        clone_local(source, &template).unwrap();
        template
    }

    /// Local HEAD lookup that bypasses the `resolve_commit` fetch,
    /// for tests that want the in-memory HEAD of a repo whose origin
    /// may have diverged from it.
    fn head_commit(dir: &Path) -> String {
        git_output(dir, &["rev-parse", "--verify", "HEAD^{commit}"]).unwrap()
    }

    #[test]
    fn clean_repo_is_clean() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        assert!(is_clean(&clone).unwrap());
    }

    #[test]
    fn dirty_repo_is_not_clean() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        fs::write(clone.join("dirty.txt"), "dirty").unwrap();
        assert!(!is_clean(&clone).unwrap());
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

    #[test]
    fn retain_commits_copies_objects_into_retain_repo() {
        // The integration test: a SHA from `clone` should be reachable in
        // `<pool_clones_dir>/.retained.git/` after `retain_commits` runs.
        // This test would fail under the original (reversed-fetch) impl
        // because nothing would actually land in the retain repo.
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let sha = head_commit(&clone);
        let pool_clones_dir = tmp.path().join("pool");
        fs::create_dir_all(&pool_clones_dir).unwrap();

        retain_commits(
            &clone,
            &pool_clones_dir,
            "test-ns",
            std::slice::from_ref(&sha),
        )
        .unwrap();

        let retain_repo = pool_clones_dir.join(".retained.git");
        assert!(retain_repo.exists(), "bare retain repo should be created");
        assert!(
            has_commit(&retain_repo, &sha).unwrap(),
            "retain repo should contain the SHA after retain_commits"
        );
    }

    #[test]
    fn retain_commits_is_idempotent() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let sha = head_commit(&clone);
        let pool_clones_dir = tmp.path().join("pool");
        fs::create_dir_all(&pool_clones_dir).unwrap();

        retain_commits(
            &clone,
            &pool_clones_dir,
            "test-ns",
            std::slice::from_ref(&sha),
        )
        .unwrap();
        // Second call must not error and must leave the SHA reachable.
        retain_commits(
            &clone,
            &pool_clones_dir,
            "test-ns",
            std::slice::from_ref(&sha),
        )
        .unwrap();

        let retain_repo = pool_clones_dir.join(".retained.git");
        assert!(has_commit(&retain_repo, &sha).unwrap());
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
        let pool_clones_dir = tmp.path().join("pool");
        fs::create_dir_all(&pool_clones_dir).unwrap();
        let stale = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string();

        retain_commits(
            &clone,
            &pool_clones_dir,
            "test-ns",
            &[real_sha.clone(), stale.clone()],
        )
        .unwrap();

        let retain_repo = pool_clones_dir.join(".retained.git");
        assert!(has_commit(&retain_repo, &real_sha).unwrap());
        assert!(!has_commit(&retain_repo, &stale).unwrap());
    }

    #[test]
    fn retain_commits_empty_list_is_noop() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let pool_clones_dir = tmp.path().join("pool");
        fs::create_dir_all(&pool_clones_dir).unwrap();

        retain_commits(&clone, &pool_clones_dir, "test-ns", &[]).unwrap();

        // Empty list shouldn't even create the retain repo (no need yet).
        assert!(!pool_clones_dir.join(".retained.git").exists());
    }

    /// Regression for task #161 (audit finding A1): a probe failure on
    /// `has_commit(clone_dir, sha)` from inside `retain_commits` must
    /// surface as an `Err`, not be silently collapsed into "SHA absent".
    /// Otherwise the retention contract is broken: the SHA is dropped
    /// from the retain set and may be GC'd before the next call.
    ///
    /// We exercise the path by pointing `clone_dir` at a path that exists
    /// but is NOT a git repository. `git cat-file -e <sha>` against a
    /// non-repo exits 128 (not 1), which `has_commit` now distinguishes
    /// from "absent" and returns as an `io::Error`. The error must
    /// propagate up through `retain_commits`.
    #[test]
    fn retain_commits_propagates_has_commit_io_error_on_clone_dir() {
        let tmp = tempfile::TempDir::new().unwrap();

        // `clone_dir` exists but is deliberately NOT a git repository, so
        // `has_commit` will fail with a non-1 exit (typically 128, "not a
        // git repository"). Under the pre-fix code this fell into
        // `.unwrap_or(false)` and the SHA was silently skipped.
        let not_a_repo = tmp.path().join("not-a-repo");
        fs::create_dir_all(&not_a_repo).unwrap();

        let pool_clones_dir = tmp.path().join("pool");
        fs::create_dir_all(&pool_clones_dir).unwrap();

        // Sanity-check: confirm the underlying probe really does return
        // Err for this path, so the test is exercising the intended code
        // path rather than e.g. an exit-1 "absent" case.
        let probe = has_commit(&not_a_repo, "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef");
        assert!(
            probe.is_err(),
            "test precondition: has_commit against a non-repo should Err, got {:?}",
            probe
        );

        let sha = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string();
        let result = retain_commits(
            &not_a_repo,
            &pool_clones_dir,
            "test-ns",
            std::slice::from_ref(&sha),
        );

        assert!(
            result.is_err(),
            "retain_commits must propagate has_commit IO error, got Ok"
        );
    }

    /// Companion to the above: a genuine "SHA absent from a valid repo"
    /// must STILL be silently skipped. The fix to A1 only tightened
    /// probe-failure handling; the best-effort behavior for stale retain
    /// lists (also exercised by `retain_commits_skips_missing_shas_gracefully`)
    /// must remain intact. This guards against accidentally turning an
    /// exit-1 absence into an Err.
    #[test]
    fn retain_commits_still_skips_genuinely_absent_sha() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let pool_clones_dir = tmp.path().join("pool");
        fs::create_dir_all(&pool_clones_dir).unwrap();
        let stale = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef".to_string();

        retain_commits(
            &clone,
            &pool_clones_dir,
            "test-ns",
            std::slice::from_ref(&stale),
        )
        .expect("genuine SHA absence must remain a silent skip, not an Err");

        // The stale SHA should not have been pushed into the retain repo.
        let retain_repo = pool_clones_dir.join(".retained.git");
        if retain_repo.exists() {
            assert!(!has_commit(&retain_repo, &stale).unwrap());
        }
    }

    /// Verify that `allocate` finds a retained SHA in `.retained.git` and
    /// fetches it into the destination slot, rather than failing with
    /// "fatal: reference is not a tree" when the SHA is absent from the
    /// template. This test catches Finding #2 (CRITICAL) from review #85.
    #[test]
    fn allocate_uses_retained_git_for_wip_sha() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let template = create_template(tmp.path(), &source);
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
        let pool_clones_dir = tmp.path().join("pool");
        fs::create_dir_all(&pool_clones_dir).unwrap();
        retain_commits(
            &wip_clone,
            &pool_clones_dir,
            "pr-1",
            std::slice::from_ref(&wip_sha),
        )
        .unwrap();

        // Reset the WIP clone to base (no longer has WIP SHA reachable from HEAD).
        run_git(&wip_clone, &["checkout", "--detach", &base_commit]).unwrap();
        run_git(&wip_clone, &["reset", "--hard", &base_commit]).unwrap();
        // Release the clone back to the pool (no pool slots for the base commit).
        release(&wip_clone, &pool_clones_dir).unwrap();

        // Now allocate a fresh dest slot requesting the WIP SHA as base_commit.
        // This should succeed via the retain repo path, not fail with "reference
        // is not a tree".
        let dest = tmp.path().join("dest");
        allocate(&pool_clones_dir, &template, &dest, &wip_sha).unwrap();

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

    /// Verify that `drop_retained_refs` removes all refs under
    /// `refs/retained/<namespace>/` and leaves other namespaces intact.
    #[test]
    fn drop_retained_refs_removes_namespace_refs() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let sha = head_commit(&clone);
        let pool_clones_dir = tmp.path().join("pool");
        fs::create_dir_all(&pool_clones_dir).unwrap();

        // Retain SHA under two different namespaces.
        retain_commits(&clone, &pool_clones_dir, "pr-1", std::slice::from_ref(&sha)).unwrap();
        retain_commits(&clone, &pool_clones_dir, "pr-2", std::slice::from_ref(&sha)).unwrap();

        let retain_repo = pool_clones_dir.join(".retained.git");

        // Both namespaces should be present initially.
        assert!(has_commit(&retain_repo, &sha).unwrap());

        // Drop only the pr-1 namespace.
        drop_retained_refs(&pool_clones_dir, "pr-1").unwrap();

        // The SHA is still reachable via pr-2's ref.
        assert!(
            has_commit(&retain_repo, &sha).unwrap(),
            "SHA should still be reachable via pr-2's ref"
        );

        // pr-1's ref is gone.
        let ref_name = format!("refs/retained/pr-1/{sha}");
        let check = Command::new("git")
            .args(["rev-parse", "--verify", &ref_name])
            .current_dir(&retain_repo)
            .output()
            .unwrap();
        assert!(
            !check.status.success(),
            "refs/retained/pr-1/<sha> should be deleted"
        );

        // Now drop pr-2 as well.
        drop_retained_refs(&pool_clones_dir, "pr-2").unwrap();

        // SHA is no longer anchored; the retain repo may still have objects
        // but the ref is gone.
        let ref_name2 = format!("refs/retained/pr-2/{sha}");
        let check2 = Command::new("git")
            .args(["rev-parse", "--verify", &ref_name2])
            .current_dir(&retain_repo)
            .output()
            .unwrap();
        assert!(
            !check2.status.success(),
            "refs/retained/pr-2/<sha> should be deleted"
        );
    }

    /// Verify that `drop_retained_refs` is a no-op when the namespace has no
    /// refs, and also a no-op when `.retained.git` doesn't exist at all.
    #[test]
    fn drop_retained_refs_is_noop_when_empty() {
        let tmp = tempfile::TempDir::new().unwrap();
        let pool_clones_dir = tmp.path().join("pool");
        fs::create_dir_all(&pool_clones_dir).unwrap();

        // No .retained.git at all — should be a no-op.
        drop_retained_refs(&pool_clones_dir, "pr-99").unwrap();

        // Create a retain repo but retain nothing under pr-99.
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();
        let sha = head_commit(&clone);
        retain_commits(&clone, &pool_clones_dir, "pr-1", &[sha]).unwrap();

        // Dropping a different namespace is a no-op.
        drop_retained_refs(&pool_clones_dir, "pr-99").unwrap();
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

        let cd = tmp.path().join("clones");
        release(&clone, &cd).unwrap();

        assert!(!clone.exists());
        assert!(cd.join("0").exists());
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

        let cd = tmp.path().join("clones");
        let err = release(&clone, &cd).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(clone.exists());
    }

    #[test]
    fn release_succeeds_with_untracked_files() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let clone = tmp.path().join("clone");
        clone_local(&source, &clone).unwrap();

        // Untracked file — release should still succeed (clean -fdx handles it)
        fs::write(clone.join("build_artifact.o"), "binary junk").unwrap();

        let cd = tmp.path().join("clones");
        release(&clone, &cd).unwrap();

        assert!(!clone.exists());
        // Verify the untracked file was cleaned
        let slot = cd.join("0");
        assert!(!slot.join("build_artifact.o").exists());
    }

    #[test]
    fn allocate_uses_recycled_slot() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let template = create_template(tmp.path(), &source);
        let commit = head_commit(&template);

        let first = tmp.path().join("first");
        clone_local(&template, &first).unwrap();
        let cd = tmp.path().join("clones");
        release(&first, &cd).unwrap();

        let dest = tmp.path().join("reused");
        allocate(&cd, &template, &dest, &commit).unwrap();

        assert!(dest.exists());
        assert_eq!(head_commit(&dest), commit);
        assert!(take_free_slot(&cd, "deadbeef").unwrap().is_none());
    }

    #[test]
    fn allocate_fetches_missing_commit_into_recycled() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let template = create_template(tmp.path(), &source);
        let old_commit = head_commit(&template);

        // Release a clone at old_commit
        let first = tmp.path().join("first");
        clone_local(&template, &first).unwrap();
        let cd = tmp.path().join("clones");
        release(&first, &cd).unwrap();

        // Add a new commit directly in the template (bypass hooks in test)
        fs::write(template.join("new.txt"), "new").unwrap();
        run_git(&template, &["add", "."]).unwrap();
        run_git(&template, &["commit", "--no-verify", "-m", "second"]).unwrap();
        let new_commit = head_commit(&template);
        assert_ne!(old_commit, new_commit);

        // Allocate with new commit — should fetch into recycled clone
        let dest = tmp.path().join("reused");
        allocate(&cd, &template, &dest, &new_commit).unwrap();

        assert!(dest.exists());
        assert_eq!(head_commit(&dest), new_commit);
    }

    #[test]
    fn allocate_falls_back_to_fresh() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let template = create_template(tmp.path(), &source);
        let commit = head_commit(&template);

        let cd = tmp.path().join("clones");
        let dest = tmp.path().join("fresh");
        allocate(&cd, &template, &dest, &commit).unwrap();

        assert!(dest.exists());
        assert_eq!(head_commit(&dest), commit);
    }

    #[test]
    fn full_cycle_allocate_release_reallocate() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let template = create_template(tmp.path(), &source);
        let commit = head_commit(&template);
        let cd = tmp.path().join("clones");

        let s1 = tmp.path().join("session1");
        allocate(&cd, &template, &s1, &commit).unwrap();
        assert_eq!(head_commit(&s1), commit);

        release(&s1, &cd).unwrap();
        assert!(!s1.exists());

        let s2 = tmp.path().join("session2");
        allocate(&cd, &template, &s2, &commit).unwrap();
        assert_eq!(head_commit(&s2), commit);
        assert!(take_free_slot(&cd, "deadbeef").unwrap().is_none());
    }

    #[test]
    fn setup_session_allocates_repos() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let template = create_template(tmp.path(), &source);
        let commit = head_commit(&template);
        let cd = tmp.path().join("clones");

        let session = tmp.path().join("session");
        setup_session(
            &session,
            &[("myrepo", template.as_path(), cd.as_path(), commit.as_str())],
        )
        .unwrap();

        assert!(session.join("files").exists());
        assert!(session.join("myrepo").join("README.md").exists());
        assert_eq!(head_commit(&session.join("myrepo")), commit);
    }

    #[test]
    fn remove_clones_preserves_other_contents() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let template = create_template(tmp.path(), &source);
        let commit = head_commit(&template);
        let cd = tmp.path().join("clones");

        let session = tmp.path().join("session");
        setup_session(
            &session,
            &[("myrepo", template.as_path(), cd.as_path(), commit.as_str())],
        )
        .unwrap();
        fs::write(session.join("files").join("spec.md"), "spec").unwrap();

        remove_clones(&session, &["myrepo"]).unwrap();

        assert!(!session.join("myrepo").exists());
        assert!(session.join("files").join("spec.md").exists());
    }

    #[test]
    fn validate_detects_dirty_and_missing_commit() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let template = create_template(tmp.path(), &source);
        let commit = head_commit(&template);
        let cd = tmp.path().join("clones");

        let session = tmp.path().join("session");
        setup_session(
            &session,
            &[("myrepo", template.as_path(), cd.as_path(), commit.as_str())],
        )
        .unwrap();

        // Make the clone dirty
        fs::write(session.join("myrepo").join("dirty.txt"), "x").unwrap();

        let problems = validate_clones(
            &session,
            &[
                ("myrepo", &commit),
                ("missing", "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
            ],
        )
        .unwrap();
        assert_eq!(problems.len(), 2);
        assert!(problems[0].contains("uncommitted"));
        assert!(problems[1].contains("does not exist"));
    }

    #[test]
    fn validate_clean_returns_empty() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let template = create_template(tmp.path(), &source);
        let commit = head_commit(&template);
        let cd = tmp.path().join("clones");

        let session = tmp.path().join("session");
        setup_session(
            &session,
            &[("myrepo", template.as_path(), cd.as_path(), commit.as_str())],
        )
        .unwrap();

        let problems = validate_clones(&session, &[("myrepo", &commit)]).unwrap();
        assert!(problems.is_empty());
    }

    // --- Tests for new helpers ported from kbtz-council/src/git.rs ---

    fn source_url(path: &Path) -> String {
        path.to_str().unwrap().to_string()
    }

    #[test]
    fn shallow_clone_without_branch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let dest = tmp.path().join("shallow");

        shallow_clone(&source_url(&source), &dest, None).unwrap();

        assert!(dest.join("README.md").exists());
        // Shallow clone should have exactly one commit reachable from HEAD
        let log = git_output(&dest, &["log", "--oneline"]).unwrap();
        assert_eq!(log.lines().count(), 1);
    }

    #[test]
    fn shallow_clone_with_branch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());

        // Determine the default branch of the source repo
        let work = tmp.path().join("source-work");
        let branch = git_output(&work, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();

        let dest = tmp.path().join("shallow-branch");
        shallow_clone(&source_url(&source), &dest, Some(&branch)).unwrap();
        assert!(dest.join("README.md").exists());
    }

    #[test]
    fn ensure_pool_branch_initial_creates_template() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let template = tmp.path().join("template");
        assert!(!template.exists());

        let sha = ensure_pool_branch(&template, &source_url(&source), None).unwrap();

        assert!(template.exists());
        assert_eq!(sha, head_commit(&template));
    }

    #[test]
    fn ensure_pool_branch_existing_template_returns_head() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let template = create_template(tmp.path(), &source);
        let expected = head_commit(&template);

        let sha = ensure_pool_branch(&template, &source_url(&source), None).unwrap();

        assert_eq!(sha, expected);
    }

    #[test]
    fn ensure_pool_branch_fetches_missing_branch() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());

        // Push a second branch to the source so we can fetch it later.
        let work = tmp.path().join("source-work");
        run_git(&work, &["checkout", "-b", "feature-x"]).unwrap();
        fs::write(work.join("feature.txt"), "feature").unwrap();
        run_git(&work, &["add", "."]).unwrap();
        run_git(&work, &["commit", "--no-verify", "-m", "feature"]).unwrap();
        run_git(&work, &["push", "origin", "feature-x"]).unwrap();

        // Determine the default branch to shallow-clone from first.
        run_git(&work, &["checkout", "-"]).unwrap();
        let default_branch = git_output(&work, &["rev-parse", "--abbrev-ref", "HEAD"]).unwrap();

        // Create a shallow template on the default branch — feature-x is not present yet.
        let template = tmp.path().join("template");
        shallow_clone(&source_url(&source), &template, Some(&default_branch)).unwrap();
        let check = Command::new("git")
            .args(["rev-parse", "--verify", "feature-x"])
            .current_dir(&template)
            .output()
            .unwrap();
        assert!(!check.status.success());

        // Now ensure_pool_branch should fetch feature-x.
        let sha = ensure_pool_branch(&template, &source_url(&source), Some("feature-x")).unwrap();
        assert!(has_commit(&template, &sha).unwrap());
    }

    // --- Concurrency tests ---

    #[test]
    fn concurrent_releases_produce_distinct_slots() {
        use std::sync::Arc;
        use std::thread;

        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let template = create_template(tmp.path(), &source);
        let cd = Arc::new(tmp.path().join("clones"));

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
            let cd = Arc::clone(&cd);
            handles.push(thread::spawn(move || release(&clone, &cd)));
        }
        for h in handles {
            h.join().unwrap().unwrap();
        }

        // Every release must have produced a distinct numeric slot.
        let mut slot_nums: Vec<u32> = std::fs::read_dir(&*cd)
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
        let template = Arc::new(create_template(tmp.path(), &source));
        let commit = Arc::new(head_commit(&template));
        let cd = Arc::new(tmp.path().join("clones"));
        let dest_root = Arc::new(tmp.path().join("dests"));
        std::fs::create_dir_all(&*dest_root).unwrap();

        // Pre-fill the pool so the allocators race on the shared slots.
        let n: u32 = 6;
        for i in 0..n {
            let clone = tmp.path().join(format!("seed{i}"));
            clone_local(&template, &clone).unwrap();
            release(&clone, &cd).unwrap();
        }

        let mut handles = Vec::new();
        for i in 0..n {
            let template = Arc::clone(&template);
            let commit = Arc::clone(&commit);
            let cd = Arc::clone(&cd);
            let dest_root = Arc::clone(&dest_root);
            handles.push(thread::spawn(move || {
                let dest = dest_root.join(format!("d{i}"));
                allocate(&cd, &template, &dest, &commit).map(|_| dest)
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
        assert!(take_free_slot(&cd, "deadbeef").unwrap().is_none());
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

    /// With the local-first resolution strategy (#142), `resolve_commit` returns
    /// the locally-known SHA for a branch that exists in the clone.  The upstream
    /// may have advanced, but callers that need freshness must pre-fetch
    /// (e.g. via `ensure_branch` / `ensure_pool_branch`).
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

        // resolve_commit resolves from local state — returns the locally-known SHA,
        // not the upstream's tip.  This is the correct behavior for local-only
        // repos (fix for #142) and is acceptable for clones because freshness
        // is the caller's responsibility (e.g. via ensure_branch).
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
        // so both local rev-parse and fetch fail.  The error message should
        // identify the ref and mention both attempts.
        let err = resolve_commit(&clone, &new_sha).unwrap_err();
        let msg = format!("{err}");
        assert!(
            msg.contains(&new_sha),
            "error should name the missing SHA; got: {msg}"
        );
        assert!(
            msg.contains("cannot resolve ref"),
            "error should use the standard prefix; got: {msg}"
        );
    }

    /// Verify that resolving a ref that exists neither locally nor on origin
    /// produces a clear error message naming the ref and the repo (#142).
    #[test]
    fn resolve_commit_fails_clearly_on_nonexistent_ref() {
        let tmp = tempfile::TempDir::new().unwrap();
        let (_source, clone) = source_and_clone(tmp.path());

        let err = resolve_commit(&clone, "no-such-branch-xyz").unwrap_err();
        let msg = format!("{err}");
        // The new error format names the ref and the repo, and describes
        // which resolution attempts were made.
        assert!(
            msg.contains("no-such-branch-xyz"),
            "error should name the bad ref; got: {msg}"
        );
        assert!(
            msg.contains("cannot resolve ref"),
            "error should use the standard 'cannot resolve ref' prefix; got: {msg}"
        );
    }

    // --- Pool anchor / misrouted-release defense ---

    #[test]
    fn pool_anchor_roundtrip() {
        let tmp = tempfile::TempDir::new().unwrap();
        let cd = tmp.path().join("clones");

        // Absent before any write.
        assert_eq!(read_pool_anchor(&cd).unwrap(), None);

        // Write creates the dir if needed and persists the value.
        write_pool_anchor(&cd, "abc123").unwrap();
        assert_eq!(read_pool_anchor(&cd).unwrap(), Some("abc123".into()));

        // Subsequent writes overwrite.
        write_pool_anchor(&cd, "def456").unwrap();
        assert_eq!(read_pool_anchor(&cd).unwrap(), Some("def456".into()));
    }

    #[test]
    fn allocate_initializes_anchor_to_template_head() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let template = create_template(tmp.path(), &source);
        let commit = head_commit(&template);
        let cd = tmp.path().join("clones");

        assert_eq!(read_pool_anchor(&cd).unwrap(), None);

        let dest = tmp.path().join("first");
        allocate(&cd, &template, &dest, &commit).unwrap();

        assert_eq!(read_pool_anchor(&cd).unwrap(), Some(commit));
    }

    #[test]
    fn allocate_does_not_overwrite_existing_anchor() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let template = create_template(tmp.path(), &source);
        let commit = head_commit(&template);
        let cd = tmp.path().join("clones");

        write_pool_anchor(&cd, "preset-anchor").unwrap();

        let dest = tmp.path().join("first");
        allocate(&cd, &template, &dest, &commit).unwrap();

        assert_eq!(read_pool_anchor(&cd).unwrap(), Some("preset-anchor".into()));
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
        let template_a = create_template(&dir_a, &source_a);
        let commit_a = head_commit(&template_a);
        let cd_a = tmp.path().join("clones_a");
        // Allocate once so the pool's anchor is set to template A's HEAD.
        let warmup = tmp.path().join("warmup");
        allocate(&cd_a, &template_a, &warmup, &commit_a).unwrap();
        release(&warmup, &cd_a).unwrap();

        // Source B: an unrelated repo. Clone B and try to release it into pool A.
        let dir_b = tmp.path().join("b");
        fs::create_dir(&dir_b).unwrap();
        let source_b = create_source_repo(&dir_b);
        let unrelated = tmp.path().join("unrelated");
        clone_local(&source_b, &unrelated).unwrap();

        let err = release(&unrelated, &cd_a).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(
            err.to_string().contains("anchor"),
            "error should mention anchor, got: {}",
            err
        );
        // Clone must not be moved on rejection.
        assert!(unrelated.exists());
    }

    #[test]
    fn release_accepts_related_clone_after_anchor_set() {
        let tmp = tempfile::TempDir::new().unwrap();
        let source = create_source_repo(tmp.path());
        let template = create_template(tmp.path(), &source);
        let commit = head_commit(&template);
        let cd = tmp.path().join("clones");

        // First allocate sets the anchor; release returns the clone.
        let s1 = tmp.path().join("s1");
        allocate(&cd, &template, &s1, &commit).unwrap();
        release(&s1, &cd).unwrap();

        // A fresh allocate + release on the same pool must still succeed.
        let s2 = tmp.path().join("s2");
        allocate(&cd, &template, &s2, &commit).unwrap();
        release(&s2, &cd).unwrap();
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

        let cd = tmp.path().join("clones");
        assert_eq!(read_pool_anchor(&cd).unwrap(), None);

        release(&clone, &cd).unwrap();
        assert!(cd.join("0").exists());
    }
}
