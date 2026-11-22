//! The mirror refuses pushes. A clone's `origin` is the pool's mirror, so
//! a `git push` run inside an allocated clone would otherwise write the
//! mirror outside clone-pool's own paths: objects that skip the
//! quarantine, a moved branch label, a changed `HEAD`. These tests push
//! from fresh and recycled clones, by remote name and by the mirror's
//! path, and check that every push fails and leaves the mirror as it was.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use clone_pool::{Pool, RepoPool, Sha};

/// Run git in `dir` without asserting success.
fn git_raw(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|e| panic!("failed to spawn git {args:?}: {e}"))
}

/// Everything about the mirror a push could change: every ref with its
/// value, and what `HEAD` names.
fn mirror_state(mirror: &Path) -> (String, String) {
    (
        common::git(
            mirror,
            &["for-each-ref", "--format=%(objectname) %(refname)"],
        ),
        common::git(mirror, &["symbolic-ref", "HEAD"]),
    )
}

/// A bare upstream with one commit on `main`, and a pool repo initialized
/// from it. Returns `(tmp, pool_dir, repo, main_tip)`.
fn pool_with_main() -> (tempfile::TempDir, PathBuf, RepoPool, Sha) {
    let tmp = tempfile::tempdir().expect("tempdir");
    let base = tmp.path();
    let upstream = base.join("upstream.git");
    let work = base.join("work");
    common::git(
        base,
        &["init", "--bare", "-b", "main", upstream.to_str().unwrap()],
    );
    common::git(
        base,
        &["clone", upstream.to_str().unwrap(), work.to_str().unwrap()],
    );
    std::fs::write(work.join("README"), "push fixture\n").unwrap();
    let tip = Sha::new(common::add_and_commit(&work, "initial"));
    common::git(&work, &["push", "origin", "main"]);

    let pool_dir = base.join("pool");
    let repo = Pool::open(&pool_dir).repo("alpha");
    repo.init(upstream.to_str().unwrap(), Some("main"))
        .expect("init");
    (tmp, pool_dir, repo, tip)
}

/// Commit in `clone` and try every push that could change the mirror,
/// asserting each one fails and the mirror is left exactly as it was,
/// without the new commit's objects.
fn assert_pushes_are_refused(clone: &Path, mirror: &Path) {
    std::fs::write(clone.join("pushed.txt"), "should not reach the mirror\n").unwrap();
    let commit = common::add_and_commit(clone, "a commit to push");
    let before = mirror_state(mirror);
    let mirror_path = mirror.to_str().unwrap();

    let attempts: [&[&str]; 6] = [
        &["push", "origin", "HEAD:main"],
        &["push", "origin", "HEAD:refs/heads/new-branch"],
        &["push", "--force", "origin", "HEAD:main"],
        &["push", "origin", "--delete", "main"],
        &["push", "origin", "HEAD:refs/retained/alpha/smuggled"],
        &["push", mirror_path, "HEAD:main"],
    ];
    for args in attempts {
        let out = git_raw(clone, args);
        assert!(
            !out.status.success(),
            "git {args:?} from {} succeeded; the mirror must refuse pushes.\nstderr: {}",
            clone.display(),
            String::from_utf8_lossy(&out.stderr),
        );
        assert_eq!(
            mirror_state(mirror),
            before,
            "git {args:?} changed the mirror's refs or HEAD"
        );
    }
    let present = git_raw(mirror, &["cat-file", "-e", &format!("{commit}^{{commit}}")]);
    assert!(
        !present.status.success(),
        "the pushed commit {commit} landed in the mirror's object store"
    );
}

/// How many recycled slots the `alpha` repo holds.
fn slot_count(pool_dir: &Path) -> usize {
    std::fs::read_dir(pool_dir.join("alpha").join("clones"))
        .map(|d| d.count())
        .unwrap_or(0)
}

#[test]
fn a_push_from_a_fresh_clone_leaves_the_mirror_unchanged() {
    let (_tmp, pool_dir, repo, tip) = pool_with_main();
    let clone = repo
        .allocate(&pool_dir.join("fresh"), tip.as_str())
        .expect("allocate");
    assert_pushes_are_refused(clone.path(), &repo.source_path());
}

#[test]
fn a_push_from_a_recycled_clone_leaves_the_mirror_unchanged() {
    let (_tmp, pool_dir, repo, tip) = pool_with_main();
    repo.allocate(&pool_dir.join("first"), tip.as_str())
        .expect("allocate")
        .release()
        .expect("release");
    assert_eq!(
        slot_count(&pool_dir),
        1,
        "the release should have produced a recycled slot"
    );
    let clone = repo
        .allocate(&pool_dir.join("second"), tip.as_str())
        .expect("allocate a recycled slot");
    assert_eq!(
        slot_count(&pool_dir),
        0,
        "the second allocation should have taken the recycled slot"
    );
    assert_pushes_are_refused(clone.path(), &repo.source_path());
}

/// A mirror built without the refusal — by an older clone-pool, or with
/// the settings removed or changed — gets it back on the next allocation.
///
/// The pack-size limit matters only on git before 2.36, where a push to a
/// hidden ref is refused but its objects still land, so on a newer git the
/// push assertions alone cannot tell it is set; the config is checked
/// directly.
#[test]
fn allocation_restores_the_refusal_on_a_mirror_without_it() {
    let (_tmp, pool_dir, repo, tip) = pool_with_main();
    let mirror = repo.source_path();
    // A later negation un-hides branches although `refs` is still listed.
    common::git(
        &mirror,
        &["config", "--add", "receive.hideRefs", "!refs/heads/"],
    );
    common::git(&mirror, &["config", "receive.maxInputSize", "0"]);
    let clone = repo
        .allocate(&pool_dir.join("upgraded"), tip.as_str())
        .expect("allocate");
    assert_eq!(
        common::git(
            &mirror,
            &["config", "--local", "--get-all", "receive.hideRefs"]
        )
        .lines()
        .last(),
        Some("refs")
    );
    assert_eq!(
        common::git(
            &mirror,
            &["config", "--local", "--get-all", "receive.maxInputSize"]
        ),
        "1"
    );
    assert_pushes_are_refused(clone.path(), &mirror);
}

/// What the pool writes itself still lands: retaining a clone's commit
/// fetches it into the mirror, and a clone can still fetch from `origin`.
#[test]
fn the_pools_own_writes_and_a_clones_fetches_still_work() {
    let (_tmp, pool_dir, repo, tip) = pool_with_main();
    let clone = repo
        .allocate(&pool_dir.join("retaining"), tip.as_str())
        .expect("allocate");
    std::fs::write(clone.path().join("wip.txt"), "work in progress\n").unwrap();
    let wip = Sha::new(common::add_and_commit(clone.path(), "wip"));
    repo.retain_commits(&clone, "alpha/pr-1", std::slice::from_ref(&wip))
        .expect("retain");
    common::git(
        &repo.source_path(),
        &["cat-file", "-e", &format!("{wip}^{{commit}}")],
    );
    common::git(clone.path(), &["fetch", "origin"]);
}
