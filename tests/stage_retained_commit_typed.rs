//! Type-safety regression for `RepoPool::stage_retained_commit` and the
//! convenience method on `AllocatedClone`.
//!
//! Background. The previous shape took a bare `&Path` for `clone_path`,
//! giving the type system no chance to reject a path that does not
//! belong to this pool. Per Rule 4 (newtype discipline), we now require
//! an `&AllocatedClone` — a typed handle whose construction is funneled
//! through `RepoPool::allocate` / `RepoPool::adopt`, both of which
//! verify pool membership. We also expose the same operation as a
//! method on `AllocatedClone` itself, where the handle's recorded
//! `repo_root` is the source of truth.
//!
//! This test exercises both surfaces.

use clone_pool::{Pool, Sha};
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

fn has_commit(dir: &Path, sha: &str) -> bool {
    Command::new("git")
        .args(["cat-file", "-e", sha])
        .current_dir(dir)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn make_bare_with_initial_commit(root: &Path) -> (PathBuf, String) {
    let bare = root.join("upstream.git");
    Command::new("git")
        .args(["init", "--bare", "--initial-branch=master"])
        .arg(&bare)
        .output()
        .unwrap();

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

/// Set up a pool with a working clone at sha-A and a retain-only sha-C,
/// and return everything the tests need.
fn setup_with_retain_only_commit() -> (
    tempfile::TempDir,
    clone_pool::RepoPool,
    clone_pool::AllocatedClone,
    clone_pool::AllocatedClone,
    String,
) {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master"))
        .expect("template init must succeed");

    let working_dest = tmp.path().join("working");
    let working = pool
        .allocate(&working_dest, &sha_a)
        .expect("allocate(working) must succeed");

    let retain_src_dest = tmp.path().join("retain-src");
    let retain_src = pool
        .allocate(&retain_src_dest, &sha_a)
        .expect("allocate(retain-src) must succeed");

    run_git(
        &retain_src_dest,
        &["config", "user.email", "test@example.com"],
    );
    run_git(&retain_src_dest, &["config", "user.name", "Test"]);
    std::fs::write(
        retain_src_dest.join("PREVIOUS_ARTIFACT.txt"),
        "previous-artifact\n",
    )
    .unwrap();
    run_git(&retain_src_dest, &["add", "PREVIOUS_ARTIFACT.txt"]);
    run_git(
        &retain_src_dest,
        &["commit", "-m", "retain-only previous artifact C"],
    );
    let sha_c = git_stdout(&retain_src_dest, &["rev-parse", "HEAD"]);

    pool.retain_commits(&retain_src, "test-ns", &[Sha::new(sha_c.clone())])
        .expect("retain_commits must succeed");

    (tmp, pool, working, retain_src, sha_c)
}

/// New typed shape on `RepoPool`: the first argument is an
/// `&AllocatedClone`, not a `&Path`.
#[test]
fn pool_stage_retained_commit_accepts_allocated_clone_handle() {
    let (_tmp, pool, working, _retain_src, sha_c) = setup_with_retain_only_commit();

    assert!(
        !has_commit(working.path(), &sha_c),
        "precondition: working clone must not yet reach sha-C"
    );

    let staged = pool
        .stage_retained_commit(&working, &Sha::new(sha_c.clone()))
        .expect("stage_retained_commit must not error on a retained commit");
    assert!(
        staged,
        "stage_retained_commit must return Ok(true) when retain has the commit"
    );

    assert!(
        has_commit(working.path(), &sha_c),
        "after stage_retained_commit, working clone must reach sha-C"
    );
}

/// New convenience surface: `AllocatedClone::stage_retained_commit`
/// uses the handle's recorded `repo_root` and does not require the
/// caller to also pass the `RepoPool`.
#[test]
fn allocated_clone_stage_retained_commit_method_works() {
    let (_tmp, _pool, working, _retain_src, sha_c) = setup_with_retain_only_commit();

    assert!(
        !has_commit(working.path(), &sha_c),
        "precondition: working clone must not yet reach sha-C"
    );

    let staged = working
        .stage_retained_commit(&Sha::new(sha_c.clone()))
        .expect("AllocatedClone::stage_retained_commit must not error");
    assert!(
        staged,
        "AllocatedClone::stage_retained_commit must return Ok(true) when retain has the commit"
    );

    assert!(
        has_commit(working.path(), &sha_c),
        "after AllocatedClone::stage_retained_commit, working clone must reach sha-C"
    );
}
