//! Regression test for issue #89 (companion fix #86): the
//! `materialize_allocation` retain probe must never abort `allocate`.
//!
//! Background. Both arms of `materialize_allocation` speculatively
//! check the bare retain repo (`<repo_dir>/retained.git`) for the
//! caller's `base_commit` before touching the template. The probe is
//! an *optimization*: if retain serves the commit, skip the template
//! refresh; otherwise fall through to the regular template path. The
//! pre-fix code used `?` to propagate `has_commit` failures from the
//! probe, which collapsed any non-`Ok(true)`-non-`Ok(false)` result
//! (i.e. probe errors) into a fatal allocate failure.
//!
//! Real-world manifestation (2026-05-26 dogfood): when `retained.git`
//! exists and the caller passes a *refname* like `"master"` as
//! `base_commit`, `git cat-file -e master` against the retain repo
//! returns exit-128 ("Not a valid object name master"). The retain
//! repo only carries refs under `refs/retained/<ns>/<sha>`, never
//! branch names — `master` is genuinely unresolvable there.
//!
//! Post-#57's stricter `has_commit` returns `Err` for non-exit-1
//! statuses (so genuine environment errors are not silently swallowed
//! as "absent"). That's correct for callers that *need* a definitive
//! "commit exists or doesn't" answer. The bug is in the *callers* of
//! the retain probe: they should treat probe `Err` the same as
//! `Ok(false)` — speculation is best-effort, never a precondition.
//!
//! Pre-fix: every PR-job iter-1 in a multi-session pool fails the
//! moment retain.git is populated AND the caller passes a refname.
//! Post-fix: the probe's `Err` is logged at debug and the allocate
//! falls through to the normal template path, which resolves the
//! refname against origin (the legitimate authority on refnames) and
//! checks out the resulting sha.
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
/// bare retain repo via the public `retain_commits` API. The commit
/// is not pushed anywhere; it exists only in `clone_dir`'s object DB
/// until `retain_commits` copies it into `retained.git`.
fn author_retain_only_commit(clone_dir: &Path) -> String {
    run_git(clone_dir, &["config", "user.email", "test@example.com"]);
    run_git(clone_dir, &["config", "user.name", "Test"]);
    std::fs::write(clone_dir.join("RETAIN_ONLY.txt"), "retain-only\n").unwrap();
    run_git(clone_dir, &["add", "RETAIN_ONLY.txt"]);
    run_git(clone_dir, &["commit", "-m", "retain-only commit"]);
    git_stdout(clone_dir, &["rev-parse", "HEAD"])
}

/// `RecycledSlot` arm: `allocate` with a refname against an existing
/// `retained.git` must succeed.
///
/// Pre-fix: the speculative retain probe calls
/// `try_fetch_retain_only_commit_into(repo_dir, dest, "master")`,
/// which calls `has_commit(retained.git, "master")`. `git cat-file -e
/// master` in the retain repo exits 128 ("Not a valid object name
/// master") because retain only carries `refs/retained/**`. The
/// strict post-#57 `has_commit` returns `Err`, the `?` propagates it
/// up through `try_fetch_retain_only_commit_into` and out of the
/// finishing closure, and `materialize_allocation` triggers the slot-
/// restoration path and ultimately returns `Err`.
///
/// Post-fix: the probe's `Err` is treated the same as `Ok(false)` —
/// the finishing closure falls through to `resolve_input_to_sha`
/// against the template/origin, resolves `"master"` to `sha-A`, and
/// `prepare_clone` checks out `sha-A`.
#[test]
fn allocate_refname_with_existing_retain_succeeds_on_recycled_slot() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master"))
        .expect("template init must succeed");

    // Populate retained.git so the `retain_repo.exists()` short-circuit
    // doesn't apply. We need two allocations: one to author the
    // retain-only commit (kept alive so its object DB isn't recycled),
    // one to release as the recyclable slot.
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
    // retain.git. Pre-fix, this fails because the retain probe runs
    // `git cat-file -e master` on retained.git, gets exit-128, and
    // propagates the error. Post-fix, the probe's Err is treated as
    // "fall through" and the regular template/origin path lands at
    // sha-A.
    let dest = tmp.path().join("clone-master");
    let result = pool.allocate(&dest, "master");
    let clone = result.expect(
        "allocate(dest, \"master\") must succeed even when retained.git \
         exists; the retain probe is an optimization, never a precondition",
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
/// Pre-fix: the FreshClone arm does
/// `retain_repo.exists() && has_commit(&retain_repo, base_commit)?`.
/// With `base_commit == "master"`, `has_commit` returns `Err` (exit-
/// 128 from cat-file against retained.git), and `?` propagates it
/// out of `materialize_allocation`, failing the allocate.
///
/// Post-fix: `has_commit` is called with `.unwrap_or(false)`, the
/// retain hit is treated as a miss, and `allocate` falls through to
/// `resolve_input_to_sha` + `clone_local` + `reset_to`.
#[test]
fn allocate_refname_with_existing_retain_succeeds_on_fresh_clone() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master"))
        .expect("template init must succeed");

    // Populate retained.git, but keep the source allocation alive so
    // its slot doesn't return to clones/ as a recyclable. We want the
    // next allocate to take the FreshClone arm (no recyclable slot
    // available).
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
         when retained.git exists; the FreshClone retain probe is an \
         optimization, never a precondition",
    );
    let head_on_dest = git_stdout(&dest, &["rev-parse", "HEAD"]);
    assert_eq!(
        head_on_dest, sha_a,
        "clone must be checked out at master's sha-A; HEAD={head_on_dest}, sha_a={sha_a}"
    );

    drop(clone);
    drop(retain_src);
}
