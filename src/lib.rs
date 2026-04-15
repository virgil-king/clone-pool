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
            "git {:?} failed: {}",
            args, stderr
        )));
    }
    Ok(())
}

fn git_output(dir: &Path, args: &[&str]) -> io::Result<String> {
    let output = Command::new("git").args(args).current_dir(dir).output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!(
            "git {:?} failed: {}",
            args, stderr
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
pub fn has_commit(dir: &Path, commit: &str) -> io::Result<bool> {
    let output = Command::new("git")
        .args(["cat-file", "-t", commit])
        .current_dir(dir)
        .output()?;
    Ok(output.status.success())
}

/// Resolve a ref (branch name, tag, HEAD, etc.) to a commit SHA in a repo.
pub fn resolve_commit(dir: &Path, refspec: &str) -> io::Result<String> {
    git_output(dir, &["rev-parse", refspec])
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
    if let Some(slot_path) = take_free_slot(pool_clones_dir, base_commit)? {
        std::fs::rename(&slot_path, dest)?;
        if let Err(e) = prepare_clone(dest, pool_template, base_commit) {
            // Clean up so next attempt doesn't find a stale dir
            let _ = std::fs::remove_dir_all(dest);
            return Err(e);
        }
        return Ok(());
    }
    // No recycled clones — clone fresh from template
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

    fn head_commit(dir: &Path) -> String {
        resolve_commit(dir, "HEAD").unwrap()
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
}
