//! Regression for #142: resolve_commit must succeed against repos with no
//! origin remote, provided the ref exists locally.
//!
//! Before the fix, `resolve_commit` unconditionally ran `git fetch origin
//! <ref>` for any moving ref (branch name, tag, HEAD).  On local-only repos
//! (no origin remote configured) the fetch fails immediately, making it
//! impossible to resolve even fully-local refs.
//!
//! The fix: attempt local `rev-parse --verify` first; only fall back to a
//! fetch when local resolution fails.

use clone_pool::resolve_commit;
use std::process::Command;
use tempfile::tempdir;

fn run_git(dir: &std::path::Path, args: &[&str]) {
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

/// Set up a minimal local-only repo with a single commit and NO origin remote.
fn init_local_repo(repo: &std::path::Path) {
    run_git(repo, &["init"]);
    run_git(repo, &["config", "user.email", "test@example.com"]);
    run_git(repo, &["config", "user.name", "test"]);
    std::fs::write(repo.join("README"), "hello").unwrap();
    run_git(repo, &["add", "."]);
    run_git(repo, &["commit", "-m", "first"]);
}

#[test]
fn resolve_commit_works_with_no_origin_remote() {
    let tmp = tempdir().unwrap();
    let repo = tmp.path();
    init_local_repo(repo);

    // Confirm there is no origin remote.
    let remotes = Command::new("git")
        .args(["remote"])
        .current_dir(repo)
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&remotes.stdout).trim().is_empty(),
        "fixture repo must have no remotes"
    );

    // Should resolve HEAD locally without trying to fetch from origin.
    let sha = resolve_commit(repo, "HEAD").expect("HEAD must resolve in local-only repo");
    assert_eq!(sha.len(), 40, "expected full 40-char SHA, got: {sha}");

    // Should also resolve the default branch by name.
    let branch_sha = resolve_commit(repo, "main")
        .or_else(|_| resolve_commit(repo, "master"))
        .expect("default branch must resolve in local-only repo");
    assert_eq!(
        branch_sha, sha,
        "branch SHA must match HEAD SHA in a single-commit repo"
    );
}

#[test]
fn resolve_commit_resolves_full_sha_in_local_only_repo() {
    let tmp = tempdir().unwrap();
    let repo = tmp.path();
    init_local_repo(repo);

    // Get the HEAD SHA via git directly (bypassing resolve_commit).
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(repo)
        .output()
        .unwrap();
    let expected_sha = String::from_utf8_lossy(&out.stdout).trim().to_string();

    // Resolving by full SHA must work without an origin.
    let resolved =
        resolve_commit(repo, &expected_sha).expect("full SHA must resolve in local-only repo");
    assert_eq!(resolved, expected_sha);
}

#[test]
fn resolve_commit_fails_clearly_on_unresolvable_ref() {
    let tmp = tempdir().unwrap();
    let repo = tmp.path();
    init_local_repo(repo);

    let err = resolve_commit(repo, "nonexistent_ref_xyz")
        .expect_err("must fail on a ref that doesn't exist locally or on origin");
    let msg = err.to_string();

    assert!(
        msg.contains("nonexistent_ref_xyz"),
        "error must name the bad ref; got: {msg}"
    );
    assert!(
        msg.contains("cannot resolve ref"),
        "error must use the standard 'cannot resolve ref' prefix; got: {msg}"
    );
}
