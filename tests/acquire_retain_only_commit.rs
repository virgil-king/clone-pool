//! Regression test for the retain-only-commit bug in the
//! `RecycledSlot` path of `allocate`.
//!
//! Background. The pool's mirror (`<repo_dir>/pool.git`) is the
//! authoritative store for in-flight WIP commits — pushed there by
//! `retain_commits` at job-yield boundaries so they survive a clone
//! being released back to the pool. These commits exist *only* in the
//! retain repo (and the originating allocation if it's still live);
//! they are deliberately absent from the bare upstream until a
//! downstream merge step pushes them there.
//!
//! Scenario the buggy `ensure_template_has_commit` would break:
//!
//! 1. Template at `sha-A` (pool just bootstrapped).
//! 2. A recycled slot at `sha-A` is sitting in `clones/` (e.g. from a
//!    prior allocate + release pair).
//! 3. The retain repo has a separate commit `sha-C` (pushed there by
//!    a yield), and `sha-C` is *not* in the template's object DB.
//! 4. The bare upstream does *not* have `sha-C` either — it's a
//!    council-private artifact until the merge service publishes it.
//! 5. A new `allocate(dest, sha-C)` call picks the recycled slot
//!    (`take_free_slot` falls back to it since no slot has `sha-C`),
//!    so the `RecycledSlot` finishing path runs.
//!
//! The buggy `ensure_template_has_commit` returned early on the
//! "retain has the commit" branch on the assumption that the
//! `FreshClone` retain fast-path would pull `sha-C` out of the retain
//! repo. But the `RecycledSlot` path does *not* fetch from the retain
//! repo — it calls `prepare_clone` which fetches from the *template*.
//! The template lacks `sha-C`, so the fetch is a no-op and the
//! subsequent `git checkout --detach sha-C` fails with
//! `fatal: unable to read tree`.
//!
//! The fix must make the `RecycledSlot` path land `sha-C` somewhere
//! it can be checked out from — either by fetching from retain into
//! the template, or by fetching directly into the freshly-renamed
//! dest. This test exercises the failure regardless of which shape
//! the fix takes: it just asserts that `allocate(dest, sha-C)`
//! succeeds and `HEAD == sha-C` afterward.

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

/// `git commit -m <message>` with the author and committer dates pinned
/// to a fixed instant, so a commit's sha depends only on its tree,
/// parent, message, and identity — never on wall-clock time. A commit
/// object embeds both timestamps, so two commits authored from identical
/// tree/parent/identity/message inputs hash identically only when this
/// is controlled explicitly; used where a test needs two independently
/// authored commits to collide on the same sha.
fn commit_with_fixed_date(dir: &Path, message: &str) {
    let out = Command::new("git")
        .args(["commit", "-m", message])
        .current_dir(dir)
        .env("GIT_AUTHOR_DATE", "2026-01-01T00:00:00Z")
        .env("GIT_COMMITTER_DATE", "2026-01-01T00:00:00Z")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git commit -m {message:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Build a bare upstream with one commit on `master` and return its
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

/// `RecycledSlot` + retain-only-commit regression.
///
/// Builds the exact disk state that triggers the bug:
///
/// - one recycled slot sitting in `clones/`, materialized by an
///   allocate + release round-trip on `sha-A`. The slot's object DB
///   carries `sha-A` only, not `sha-C`;
/// - the retain repo carries `sha-C`, pushed there by `retain_commits`
///   on a *separate* live allocation that we deliberately do not
///   release (so its `sha-C`-bearing odb doesn't become a second
///   slot that would short-circuit `take_free_slot`);
/// - the template is unchanged at `sha-A`;
/// - the bare upstream is unchanged at `sha-A` (so a `fetch origin
///   sha-C` would either fail or be a no-op — both of which the fix
///   must avoid attempting).
///
/// Two simultaneous allocations are needed to set this up — one for
/// the retain source and one for the recyclable slot — because
/// `retain_commits` only accepts an `AllocatedClone` (not a raw
/// path) and `release` needs a live handle to consume.
///
/// Then `allocate(dest, sha-C)`. `take_free_slot` doesn't find a slot
/// containing `sha-C`, falls back to the lone slot, and we land in
/// the `RecycledSlot` finishing pass — which is exactly the path the
/// old `ensure_template_has_commit` shortcut broke.
#[test]
fn allocate_succeeds_for_retain_only_commit_via_recycled_slot() {
    let tmp = tempdir().unwrap();

    // 1) Bare upstream at sha-A. Pool bootstraps against it.
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    let initialized = pool
        .init(bare.to_str().unwrap(), Some("master"))
        .expect("template init must succeed");
    assert_eq!(initialized.as_str(), sha_a);

    // 2) Two parallel allocations from a freshly-bootstrapped pool.
    //    Both are FreshClone (no recycled slots exist yet).
    //
    //    `retain_src` is the source we'll author sha-C in and push to
    //    the mirror's retained refs via `retain_commits`. We keep it
    //    alive (no release) so sha-C never becomes a second recycled
    //    slot.
    //
    //    `to_recycle` is the future recycled slot. We release it as
    //    a clean sha-A clone — its odb will not contain sha-C.
    let retain_src_dest = tmp.path().join("retain-src");
    let retain_src = pool
        .allocate(&retain_src_dest, &sha_a)
        .expect("allocate(retain-src) must succeed");
    let to_recycle_dest = tmp.path().join("to-recycle");
    let to_recycle = pool
        .allocate(&to_recycle_dest, &sha_a)
        .expect("allocate(to-recycle) must succeed");

    // 3) Author commit-C in `retain_src`. Not on bare, not on
    //    template — purely council-private until merged.
    run_git(
        &retain_src_dest,
        &["config", "user.email", "test@example.com"],
    );
    run_git(&retain_src_dest, &["config", "user.name", "Test"]);
    // allocate already detached HEAD at sha-A; commit advances HEAD
    // off any branch so we don't accidentally publish anywhere.
    std::fs::write(retain_src_dest.join("RETAIN_ONLY.txt"), "retain-only\n").unwrap();
    run_git(&retain_src_dest, &["add", "RETAIN_ONLY.txt"]);
    run_git(&retain_src_dest, &["commit", "-m", "retain-only commit C"]);
    let sha_c = git_stdout(&retain_src_dest, &["rev-parse", "HEAD"]);
    assert_ne!(sha_a, sha_c);

    // Bare must not have sha-C — confirms our setup matches the
    // contract.
    let bare_has_c = Command::new("git")
        .args(["cat-file", "-e", &sha_c])
        .current_dir(&bare)
        .status()
        .unwrap();
    assert!(
        !bare_has_c.success(),
        "test setup: sha-C must not be on the bare upstream"
    );

    // 4) Push sha-C into the pool's mirror via the public API. This
    //    adds a ref under the `test-ns` namespace's encoded prefix
    //    anchoring the object.
    pool.retain_commits(&retain_src, "test-ns", &[Sha::new(sha_c.clone())])
        .expect("retain_commits must succeed");

    // 5) Release `to_recycle` to produce the lone recycled slot.
    //    HEAD is still at sha-A here (we never wrote anything to
    //    this clone), so the slot's object DB ends with sha-A only.
    to_recycle.release().expect("release must succeed");

    // 6) Keep `retain_src` alive across the test — its odb has
    //    sha-C, but it's outside `clones/` so the slot scan ignores
    //    it. Releasing it would create a second slot that *does*
    //    have sha-C in odb, and `take_free_slot` would prefer it,
    //    side-stepping the bug.
    //
    // (Sanity setup-assertions removed: they hardcoded internal pool
    // layout — `clones/0` and `template/` paths under the pool root —
    // which violates the no-peer-internals rule for test consumers. The
    // post-allocate assertion at the bottom already closes the bug
    // condition: if the buggy retain-skip path is reactivated, allocate
    // fails with `unable to read tree`. If clone-pool ever exposes
    // public accessors for slot / template paths, the sanity checks
    // could be restored through those.)

    // 7) Ask the pool for sha-C. With the buggy
    //    `ensure_template_has_commit` skip-on-retain rule this
    //    fails: the retain-has-commit branch fires, the origin
    //    refresh is skipped, then `prepare_clone` fetches from the
    //    template (which lacks sha-C) and `git checkout --detach
    //    sha-C` fails with `unable to read tree`.
    let dest = tmp.path().join("clone-c");
    let result = pool.allocate(&dest, &sha_c);

    let clone = result.expect(
        "allocate must land sha-C from the retain repo into the recycled \
         slot before checkout; a failure here means the retain-only-commit \
         bug in the RecycledSlot path is back",
    );
    let head_on_dest = git_stdout(&dest, &["rev-parse", "HEAD"]);
    assert_eq!(head_on_dest, sha_c, "clone must be checked out at sha-C");

    drop(clone);
    drop(retain_src);
}

/// The retain-fast-path's own `git fetch` requires a *complete* object id
/// (a fetch by abbreviation fails with "couldn't find remote ref"), so
/// gating the fast path on "is this a sha at all" is not enough by
/// itself — the fetch step must also resolve an abbreviation to its full
/// sha before fetching. This covers both `materialize_allocation` arms
/// (`RecycledSlot` via a recycled slot, `FreshClone` via a second,
/// independent pool with no recycled slots) with an *abbreviated*
/// retain-only sha, mirroring
/// `allocate_succeeds_for_retain_only_commit_via_recycled_slot` above.
#[test]
fn allocate_succeeds_for_abbreviated_retain_only_commit() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master"))
        .expect("template init must succeed");

    // Author a retain-only commit and push it under an abbreviation-only
    // reach: `sha_c` itself is never used as the allocate input below.
    let retain_src_dest = tmp.path().join("retain-src");
    let retain_src = pool
        .allocate(&retain_src_dest, &sha_a)
        .expect("allocate(retain-src) must succeed");
    run_git(
        &retain_src_dest,
        &["config", "user.email", "test@example.com"],
    );
    run_git(&retain_src_dest, &["config", "user.name", "Test"]);
    std::fs::write(retain_src_dest.join("RETAIN_ONLY.txt"), "retain-only\n").unwrap();
    run_git(&retain_src_dest, &["add", "RETAIN_ONLY.txt"]);
    commit_with_fixed_date(&retain_src_dest, "retain-only commit C");
    let sha_c = git_stdout(&retain_src_dest, &["rev-parse", "HEAD"]);
    let abbrev_c = &sha_c[..8];
    pool.retain_commits(&retain_src, "test-ns", &[Sha::new(sha_c.clone())])
        .expect("retain_commits must succeed");

    // RecycledSlot arm: a released sha-A slot exists, so allocate with
    // the abbreviation lands in the RecycledSlot finishing pass.
    let to_recycle_dest = tmp.path().join("to-recycle");
    let to_recycle = pool
        .allocate(&to_recycle_dest, &sha_a)
        .expect("allocate(to-recycle) must succeed");
    to_recycle.release().expect("release must succeed");

    let recycled_dest = tmp.path().join("clone-c-recycled");
    let recycled_clone = pool.allocate(&recycled_dest, abbrev_c).expect(
        "allocate(dest, abbreviated sha-C) must succeed on the RecycledSlot \
         path; a failure here means the retain fetch can't handle an \
         abbreviation",
    );
    assert_eq!(
        git_stdout(&recycled_dest, &["rev-parse", "HEAD"]),
        sha_c,
        "RecycledSlot clone must be checked out at the full sha-C"
    );
    drop(recycled_clone);

    // FreshClone arm: a second, independent pool with no recycled slots,
    // seeded with the same retain-only commit.
    let pool_root_2 = tmp.path().join("pool2");
    let pool2 = Pool::open(&pool_root_2).repo("myrepo");
    pool2
        .init(bare.to_str().unwrap(), Some("master"))
        .expect("template init must succeed");
    let retain_src_2_dest = tmp.path().join("retain-src-2");
    let retain_src_2 = pool2
        .allocate(&retain_src_2_dest, &sha_a)
        .expect("allocate(retain-src-2) must succeed");
    run_git(
        &retain_src_2_dest,
        &["config", "user.email", "test@example.com"],
    );
    run_git(&retain_src_2_dest, &["config", "user.name", "Test"]);
    std::fs::write(retain_src_2_dest.join("RETAIN_ONLY.txt"), "retain-only\n").unwrap();
    run_git(&retain_src_2_dest, &["add", "RETAIN_ONLY.txt"]);
    commit_with_fixed_date(&retain_src_2_dest, "retain-only commit C");
    let sha_c_2 = git_stdout(&retain_src_2_dest, &["rev-parse", "HEAD"]);
    assert_eq!(
        sha_c_2, sha_c,
        "same tree/parent/identity/message/date must reproduce sha-C"
    );
    pool2
        .retain_commits(&retain_src_2, "test-ns", &[Sha::new(sha_c_2)])
        .expect("retain_commits must succeed");

    // No release on pool2 — clones/ is empty, so this is the FreshClone arm.
    let fresh_dest = tmp.path().join("clone-c-fresh");
    let fresh_clone = pool2.allocate(&fresh_dest, abbrev_c).expect(
        "allocate(dest, abbreviated sha-C) must succeed on the FreshClone \
         path; a failure here means the retain fetch can't handle an \
         abbreviation",
    );
    assert_eq!(
        git_stdout(&fresh_dest, &["rev-parse", "HEAD"]),
        sha_c,
        "FreshClone clone must be checked out at the full sha-C"
    );

    drop(fresh_clone);
    drop(retain_src_2);
    drop(retain_src);
}
