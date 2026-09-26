//! Regression test for issue #89 (companion fix #86): the
//! `materialize_allocation` retain probe must never abort `allocate`.
//!
//! Background. Both arms of `materialize_allocation` speculatively
//! check the retain repo (the pool's mirror) for the caller's
//! `base_commit` before falling back to the regular template path. The
//! probe only ever runs for a full object id — the retain repo is the
//! pool's mirror, so a refname would always resolve there too (to
//! whatever local tip it last landed), and taking the fast path on it
//! would check out that stale local tip instead of asking origin for
//! the branch's current one. Retain-only commits are themselves always
//! addressed by sha, so this exclusion never hides a real retain hit.
//!
//! These tests exercise `allocate` with a *refname* (`"master"`) as
//! `base_commit` while the mirror also holds an unrelated retained
//! commit. Because `"master"` is not a full object id, the retain probe
//! is skipped outright and `allocate` falls through to the regular
//! `resolve_input_to_sha` + template path — which must land the clone
//! at the branch's real tip regardless of the unrelated retained
//! commit sitting in the same mirror.
//!
//! Two variants exercise both retain-probe call sites:
//!   - `recycled_slot` — a slot has been released back to the pool,
//!     so `allocate` takes the `RecycledSlot` arm.
//!   - `fresh_clone` — no recyclable slot exists, so `allocate` takes
//!     the `FreshClone` arm.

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

/// Build a bare upstream with one commit on `master`, returning its
/// path plus the SHA at `master`.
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

/// Author a commit on top of `parent_sha` inside `clone_dir`, returning
/// its SHA. Used to mint a "retain-only" commit we can push into the
/// mirror via the public `retain_commits` API. The commit is not
/// pushed anywhere; it exists only in `clone_dir`'s object DB until
/// `retain_commits` copies it into the mirror.
fn author_retain_only_commit(clone_dir: &Path) -> String {
    run_git(clone_dir, &["config", "user.email", "test@example.com"]);
    run_git(clone_dir, &["config", "user.name", "Test"]);
    std::fs::write(clone_dir.join("RETAIN_ONLY.txt"), "retain-only\n").unwrap();
    run_git(clone_dir, &["add", "RETAIN_ONLY.txt"]);
    run_git(clone_dir, &["commit", "-m", "retain-only commit"]);
    git_stdout(clone_dir, &["rev-parse", "HEAD"])
}

/// `RecycledSlot` arm: `allocate` with a refname against a mirror that
/// also holds an unrelated retained commit must still land the clone
/// at the branch's real tip.
///
/// `"master"` is not a full object id, so the speculative retain probe
/// (`try_fetch_retain_only_commit_into`) is skipped entirely; the
/// finishing closure falls through to `resolve_input_to_sha` against
/// the template/origin, resolves `"master"` to `sha-A`, and
/// `prepare_clone` checks out `sha-A`.
#[test]
fn allocate_refname_with_existing_retain_succeeds_on_recycled_slot() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master"))
        .expect("template init must succeed");

    // Populate the mirror's retained refs so the `retain_repo.exists()`
    // short-circuit doesn't apply. We need two allocations: one to
    // author the retain-only commit (kept alive so its object DB isn't
    // recycled), one to release as the recyclable slot.
    let retain_src_dest = tmp.path().join("retain-src");
    let retain_src = pool
        .allocate(&retain_src_dest, &sha_a)
        .expect("allocate(retain-src) must succeed");
    let to_recycle_dest = tmp.path().join("to-recycle");
    let to_recycle = pool
        .allocate(&to_recycle_dest, &sha_a)
        .expect("allocate(to-recycle) must succeed");

    let retain_sha = author_retain_only_commit(&retain_src_dest);
    pool.retain_commits(&retain_src, "test-ns", &[Sha::new(retain_sha.clone())])
        .expect("retain_commits must succeed");

    // Release the recyclable slot so the next allocate takes the
    // RecycledSlot arm of materialize_allocation.
    to_recycle.release().expect("release must succeed");

    // Now: allocate with the REFNAME "master" against the populated
    // mirror. The retain probe is skipped ("master" isn't a full object
    // id); the regular template/origin path lands at sha-A.
    let dest = tmp.path().join("clone-master");
    let result = pool.allocate(&dest, "master");
    let clone = result.expect(
        "allocate(dest, \"master\") must succeed with an unrelated commit \
         retained in the mirror; the retain probe is an optimization, \
         never a precondition",
    );
    let head_on_dest = git_stdout(&dest, &["rev-parse", "HEAD"]);
    assert_eq!(
        head_on_dest, sha_a,
        "clone must be checked out at master's sha-A; HEAD={head_on_dest}, sha_a={sha_a}"
    );

    drop(clone);
    drop(retain_src);
}

/// `FreshClone` arm: same shape as the test above, but the pool has
/// *no* recyclable slot at allocate time, so `materialize_allocation`
/// takes the `FreshClone` arm.
///
/// `"master"` is not a full object id, so the FreshClone arm's retain
/// probe (`has_commit(&retain_repo, base_commit)`) is skipped; `allocate`
/// falls through to `resolve_input_to_sha` + `clone_local` + `reset_to`.
#[test]
fn allocate_refname_with_existing_retain_succeeds_on_fresh_clone() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master"))
        .expect("template init must succeed");

    // Populate the mirror's retained refs, but keep the source
    // allocation alive so its slot doesn't return to clones/ as a
    // recyclable. We want the next allocate to take the FreshClone arm
    // (no recyclable slot available).
    let retain_src_dest = tmp.path().join("retain-src");
    let retain_src = pool
        .allocate(&retain_src_dest, &sha_a)
        .expect("allocate(retain-src) must succeed");
    let retain_sha = author_retain_only_commit(&retain_src_dest);
    pool.retain_commits(&retain_src, "test-ns", &[Sha::new(retain_sha.clone())])
        .expect("retain_commits must succeed");

    // No release — so clones/ is empty, take_free_slot returns None,
    // and the next allocate takes the FreshClone arm.
    let dest = tmp.path().join("clone-master");
    let result = pool.allocate(&dest, "master");
    let clone = result.expect(
        "allocate(dest, \"master\") on the FreshClone path must succeed \
         with an unrelated commit retained in the mirror; the FreshClone \
         retain probe is an optimization, never a precondition",
    );
    let head_on_dest = git_stdout(&dest, &["rev-parse", "HEAD"]);
    assert_eq!(
        head_on_dest, sha_a,
        "clone must be checked out at master's sha-A; HEAD={head_on_dest}, sha_a={sha_a}"
    );

    drop(clone);
    drop(retain_src);
}
