//! Regression test for the stale-template bug in `allocate` (the
//! library-level name for what the CLI calls `acquire`).
//!
//! When the bare upstream advances *after* the pool's template was
//! created, callers asking for the new tip used to fail with
//! `fatal: unable to read tree` (or `reference is not a tree`),
//! because the template's local object database hadn't been refreshed
//! and the requested commit simply isn't there.
//!
//! The fix: `allocate` fetches the requested ref from the template's
//! origin (the bare upstream) before checking out, so a freshly-pushed
//! commit on the bare is materialized into the template's object DB
//! before any clone-and-reset attempt runs.

use clone_pool::Pool;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::tempdir;

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

fn git_stdout(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Build a bare upstream with one commit on `master` and return its
/// path plus the SHA at `master`.
fn make_bare_with_initial_commit(root: &Path) -> (PathBuf, String) {
    // Bare upstream.
    let bare = root.join("upstream.git");
    Command::new("git")
        .args(["init", "--bare", "--initial-branch=master"])
        .arg(&bare)
        .output()
        .unwrap();

    // Working clone we use to push the initial commit.
    let work = root.join("upstream-work");
    Command::new("git")
        .args(["clone"])
        .arg(&bare)
        .arg(&work)
        .output()
        .unwrap();
    run_git(&work, &["config", "user.email", "test@example.com"]);
    run_git(&work, &["config", "user.name", "Test"]);
    run_git(&work, &["checkout", "-B", "master"]);
    std::fs::write(work.join("README.md"), "# initial\n").unwrap();
    run_git(&work, &["add", "."]);
    run_git(&work, &["commit", "-m", "initial"]);
    run_git(&work, &["push", "-u", "origin", "master"]);

    let sha_a = git_stdout(&bare, &["rev-parse", "refs/heads/master"]);
    (bare, sha_a)
}

/// Advance the bare upstream's `master` by one commit *without* going
/// through the clone-pool API. Uses low-level plumbing
/// (`hash-object`/`mktree`/`commit-tree`/`update-ref`) so we don't
/// need an intermediate worktree clone and don't accidentally update
/// any clone-pool-managed state.
///
/// Returns the new SHA at `master`.
fn advance_bare_one_commit(bare: &Path, parent_sha: &str, blob_contents: &str) -> String {
    // Stage a blob.
    let mut child = Command::new("git")
        .args(["hash-object", "-w", "--stdin"])
        .current_dir(bare)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(blob_contents.as_bytes())
            .unwrap();
    }
    let blob_out = child.wait_with_output().unwrap();
    assert!(
        blob_out.status.success(),
        "hash-object failed: {}",
        String::from_utf8_lossy(&blob_out.stderr)
    );
    let blob_sha = String::from_utf8_lossy(&blob_out.stdout).trim().to_string();

    // Build a tree containing just that blob as "NEW.txt".
    let mut tree_child = Command::new("git")
        .args(["mktree"])
        .current_dir(bare)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let entry = format!("100644 blob {blob_sha}\tNEW.txt\n");
        tree_child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(entry.as_bytes())
            .unwrap();
    }
    let tree_out = tree_child.wait_with_output().unwrap();
    assert!(
        tree_out.status.success(),
        "mktree failed: {}",
        String::from_utf8_lossy(&tree_out.stderr)
    );
    let tree_sha = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();

    // commit-tree <tree> -p <parent> -m "advance"
    let commit_out = Command::new("git")
        .args(["commit-tree", &tree_sha, "-p", parent_sha, "-m", "advance"])
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .current_dir(bare)
        .output()
        .unwrap();
    assert!(
        commit_out.status.success(),
        "commit-tree failed: {}",
        String::from_utf8_lossy(&commit_out.stderr)
    );
    let new_sha = String::from_utf8_lossy(&commit_out.stdout)
        .trim()
        .to_string();

    // Fast-forward master.
    run_git(
        bare,
        &["update-ref", "refs/heads/master", &new_sha, parent_sha],
    );
    new_sha
}

/// The smoking-gun regression: allocate must succeed for a SHA the
/// bare upstream learned about *after* the pool's template was
/// bootstrapped. Without the fix, the allocate flow clones from the
/// stale template and tries `git checkout --detach <sha-B>`, which
/// fails because the template's object DB doesn't contain `<sha-B>`.
#[test]
fn allocate_succeeds_after_bare_upstream_advances() {
    let tmp = tempdir().unwrap();

    // 1) Bare upstream at sha-A.
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());

    // 2) Pool bootstrapped against the bare. Template now has sha-A.
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    let initialized = pool
        .init(bare.to_str().unwrap(), Some("master"))
        .expect("template init must succeed");
    assert_eq!(initialized.as_str(), sha_a);

    // 3) Advance the bare to sha-B *without* touching the pool.
    let sha_b = advance_bare_one_commit(&bare, &sha_a, "new contents\n");
    assert_ne!(sha_a, sha_b);

    // 4) Ask the pool for sha-B. This is the path the fix targets.
    let dest = tmp.path().join("clone-b");
    let result = pool.allocate(&dest, &sha_b);

    // 5) Must succeed and check out sha-B.
    let clone = result.expect(
        "allocate must fetch sha-B from the bare upstream and check it out; \
         a failure here means the stale-template bug is back",
    );
    let head_on_dest = git_stdout(&dest, &["rev-parse", "HEAD"]);
    assert_eq!(head_on_dest, sha_b, "clone must be checked out at sha-B");
    // Drop the clone explicitly so the tempdir cleanup doesn't trip over
    // an outstanding allocation record (release would be nicer but it's
    // not required for the regression).
    drop(clone);
}
