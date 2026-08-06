//! `RepoPool::resolve` must succeed against repos with no origin remote,
//! provided the ref exists locally. It attempts local
//! `rev-parse --verify` first and only falls back to a fetch from
//! origin when local resolution fails.

use clone_pool::Pool;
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

/// Set up a minimal local-only repo with a single commit and NO origin
/// remote, then point a `RepoPool` at it as its template directory.
/// Returns (pool_root, repo_name) for opening with `Pool::open`.
fn init_local_only_template() -> (tempfile::TempDir, String) {
    let tmp = tempdir().unwrap();
    let name = "local-only";

    // Use the pool's typed template-path accessor instead of peering at
    // the on-disk layout.
    let template = Pool::open(tmp.path()).repo(name).template_path();
    std::fs::create_dir_all(&template).unwrap();
    run_git(&template, &["init"]);
    run_git(&template, &["config", "user.email", "test@example.com"]);
    run_git(&template, &["config", "user.name", "test"]);
    std::fs::write(template.join("README"), "hello").unwrap();
    run_git(&template, &["add", "."]);
    run_git(&template, &["commit", "-m", "first"]);

    // Confirm there is no origin remote on the template.
    let remotes = Command::new("git")
        .args(["remote"])
        .current_dir(&template)
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&remotes.stdout).trim().is_empty(),
        "template must have no remotes for this test"
    );

    (tmp, name.to_string())
}

#[test]
fn resolve_works_with_no_origin_remote() {
    let (tmp, name) = init_local_only_template();
    let repo = Pool::open(tmp.path()).repo(&name);

    // Should resolve HEAD locally without trying to fetch from origin.
    let sha = repo
        .resolve("HEAD")
        .expect("HEAD must resolve in local-only repo");
    assert_eq!(
        sha.as_str().len(),
        40,
        "expected full 40-char SHA, got: {sha}"
    );

    // Should also resolve the default branch by name.
    let branch_sha = repo
        .resolve("main")
        .or_else(|_| repo.resolve("master"))
        .expect("default branch must resolve in local-only repo");
    assert_eq!(
        branch_sha, sha,
        "branch SHA must match HEAD SHA in a single-commit repo"
    );
}

#[test]
fn resolve_works_for_full_sha_in_local_only_repo() {
    let (tmp, name) = init_local_only_template();
    let repo = Pool::open(tmp.path()).repo(&name);

    // Get HEAD via the public API itself; we want to round-trip the SHA.
    let head_sha = repo.resolve("HEAD").unwrap();

    let resolved = repo
        .resolve(&head_sha)
        .expect("full SHA must resolve in local-only repo");
    assert_eq!(resolved, head_sha);
}

#[test]
fn resolve_fails_clearly_on_unresolvable_ref() {
    let (tmp, name) = init_local_only_template();
    let repo = Pool::open(tmp.path()).repo(&name);

    let err = repo
        .resolve("nonexistent_ref_xyz")
        .expect_err("must fail on a ref that doesn't exist locally or on origin");
    let msg = err.to_string();

    assert!(
        msg.contains("nonexistent_ref_xyz"),
        "error must name the bad ref; got: {msg}"
    );
    assert!(
        msg.contains("cannot resolve"),
        "error must say what it could not do; got: {msg}"
    );
    assert!(
        msg.contains("Supply a branch name, a tag, or a full commit SHA"),
        "error must state the correction to make; got: {msg}"
    );
}
