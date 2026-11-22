//! Regression test for issue #56: `ensure_template_has_commit`
//! short-circuits for **symbolic refs** (e.g. `"master"`) that have a
//! stale local version, causing `allocate` to silently use stale data
//! when the bare upstream has advanced.
//!
//! Companion to `acquire_fetches_bare.rs`, which covers the SHA path:
//! when `allocate` is called with a full SHA the bare upstream learned
//! about *after* the template was bootstrapped, `has_commit` on the
//! stale template returns `false` (the sha isn't in the local odb) and
//! the fetch fires. That path is healthy.
//!
//! This test covers the **refname** path. Calling `allocate(dest,
//! "master")` against a stale template, where `refs/heads/master` in
//! the template points at the bootstrap-time sha (`sha-A`) and the
//! bare upstream has since advanced to `sha-B`:
//!
//! - The buggy code runs `git cat-file -e master` against the
//!   template. Git resolves `master` to the stale local sha (`sha-A`)
//!   and the cat-file succeeds. `has_commit` returns `true`. The
//!   fetch is skipped. The clone is checked out at `sha-A`.
//! - The fixed code recognizes that `commit` is not a 40-char sha and
//!   refuses to short-circuit on `has_commit` — it always fetches
//!   `master` from the template's origin, which updates
//!   `refs/heads/master` to `sha-B`. The clone is then checked out at
//!   `sha-B`.
//!
//! Real git via `std::process::Command` mirrors the pattern in
//! `tests/acquire_fetches_bare.rs` (including the low-level
//! plumbing used to advance the bare without touching the pool).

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

/// Advance the bare upstream's `master` by one commit without going
/// through the clone-pool API. Plumbing-only (`hash-object`/`mktree`/
/// `commit-tree`/`update-ref`) so we don't accidentally update any
/// clone-pool-managed state. Returns the new SHA at `master`.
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

    // Build a tree containing that blob as "NEW.txt".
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

/// The smoking-gun for issue #56. Allocate with a *refname* (not a
/// SHA) must follow the upstream's current tip even when the
/// template's local `refs/heads/<branch>` is stale.
///
/// Without the fix:
///   - `ensure_template_has_commit(template, "master")` runs
///     `git cat-file -e master` against the template, which resolves
///     `master` via the local `refs/heads/master` (stale, at sha-A).
///     cat-file succeeds, the function returns Ok early, no fetch
///     happens. `prepare_clone` then does `git checkout --detach
///     master`, which checks out the stale sha-A.
///   - Assertion fails: `HEAD == sha-A`, expected sha-B.
///
/// With the fix:
///   - The `has_commit` short-circuit is gated on `looks_like_sha` —
///     `"master"` doesn't qualify, so we fall through to the fetch
///     against origin. The fetch updates `refs/heads/master` to sha-B.
///   - `prepare_clone`'s checkout lands at sha-B. Assertion passes.
#[test]
fn allocate_with_refname_follows_advanced_bare_upstream() {
    let tmp = tempdir().unwrap();

    // 1) Bare upstream at sha-A.
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());

    // 2) Pool bootstrapped against the bare. Template's
    //    `refs/heads/master` now points at sha-A.
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    let initialized = pool
        .init(bare.to_str().unwrap(), Some("master"))
        .expect("template init must succeed");
    assert_eq!(initialized.as_str(), sha_a);

    // 3) Advance the bare to sha-B *without* touching the pool.
    let sha_b = advance_bare_one_commit(&bare, &sha_a, "new contents\n");
    assert_ne!(sha_a, sha_b);

    // 4) Ask the pool for "master" — the symbolic refname, not the
    //    sha. This is the path exposed by issue #56: the buggy
    //    `ensure_template_has_commit` sees that `master` resolves
    //    locally (to the stale sha-A) and skips the fetch.
    let dest = tmp.path().join("clone-master");
    let result = pool.allocate(&dest, "master");

    // 5) Must succeed and check out the *current* bare master (sha-B),
    //    not the stale local master (sha-A).
    let clone =
        result.expect("allocate(dest, \"master\") must succeed against an advanced bare upstream");
    let head_on_dest = git_stdout(&dest, &["rev-parse", "HEAD"]);
    assert_eq!(
        head_on_dest, sha_b,
        "clone must follow the bare upstream's current master (sha-B), \
         not the template's stale local master (sha-A); HEAD={head_on_dest}, \
         sha_a={sha_a}, sha_b={sha_b}"
    );
    drop(clone);
}

/// Build a bare upstream with `main` plus one commit on each of
/// `branches`, each commit's tree distinct from every other so a caller
/// can tell, from the sha alone, which branch it came from. Returns the
/// bare's path as a `String` (`RepoPool::init`/`ls-remote` take `&str`
/// or a URL) alongside the `TempDir` guard that must stay alive for the
/// bare to survive.
fn upstream_with_branches(branches: &[&str]) -> (String, PathBuf, tempfile::TempDir) {
    let tmp = tempdir().unwrap();
    let bare = tmp.path().join("upstream.git");
    Command::new("git")
        .args(["init", "--bare", "--initial-branch=main"])
        .arg(&bare)
        .output()
        .unwrap();

    let work = tmp.path().join("upstream-work");
    Command::new("git")
        .args(["clone"])
        .arg(&bare)
        .arg(&work)
        .output()
        .unwrap();
    run_git(&work, &["config", "user.email", "test@example.com"]);
    run_git(&work, &["config", "user.name", "Test"]);
    run_git(&work, &["checkout", "-B", "main"]);
    std::fs::write(work.join("README.md"), "# main\n").unwrap();
    run_git(&work, &["add", "."]);
    run_git(&work, &["commit", "-m", "initial"]);
    run_git(&work, &["push", "-u", "origin", "main"]);

    for &branch in branches {
        run_git(&work, &["checkout", "-b", branch, "main"]);
        std::fs::write(work.join(format!("{branch}.txt")), format!("{branch}\n")).unwrap();
        run_git(&work, &["add", "."]);
        run_git(&work, &["commit", "-m", &format!("{branch}: distinct tip")]);
        run_git(&work, &["push", "-u", "origin", branch]);
    }

    (bare.to_str().unwrap().to_string(), bare, tmp)
}

/// Two writers concurrently initializing **different** branches on the
/// same mirror must not share fetch state, so each branch ref lands at
/// its own upstream commit and never at another branch's commit.
/// `ensure_branch` resolves a missing branch to a concrete upstream oid,
/// fetches that oid directly, and creates the ref under a
/// compare-and-swap; nothing is carried between those steps in
/// repo-wide state, so two threads resolving different branches cannot
/// hand each other the wrong commit.
///
/// The two `ensure_branch` calls genuinely run concurrently (real OS
/// threads via `std::thread::scope`, not sequential calls dressed up as
/// concurrent) against branches whose tips are distinct commits, so a
/// misattribution is observable: each thread's returned sha must match
/// the *same-named* branch's tip at the upstream, never the other
/// branch's tip.
#[test]
fn concurrent_branch_init_never_points_a_branch_at_another_branch() {
    let (up, bare, _g) = upstream_with_branches(&["topic-a", "topic-b"]);
    let tmp = tempdir().unwrap();
    let repo = Pool::open(tmp.path()).repo("r");
    repo.init(&up, Some("main")).unwrap();

    let (a, b) = std::thread::scope(|s| {
        let ra = &repo;
        let rb = &repo;
        let ta = s.spawn(move || ra.ensure_branch("topic-a").unwrap());
        let tb = s.spawn(move || rb.ensure_branch("topic-b").unwrap());
        (ta.join().unwrap(), tb.join().unwrap())
    });

    let expect =
        |br: &str| -> String { git_stdout(&bare, &["rev-parse", &format!("refs/heads/{br}")]) };
    assert_eq!(a.as_str(), expect("topic-a"), "topic-a got its own commit");
    assert_eq!(b.as_str(), expect("topic-b"), "topic-b got its own commit");
    let mirror = repo.source_path();
    for br in ["topic-a", "topic-b"] {
        assert_eq!(
            git_stdout(&mirror, &["rev-parse", &format!("refs/heads/{br}")]),
            expect(br),
            "the mirror's {br} label points at {br}'s own commit"
        );
    }
}

/// A hex-shaped branch name (e.g. `cafe`) is the sharper form of issue
/// #56: nothing stops a branch from being named entirely in lowercase
/// hex, so `"cafe"` is simultaneously a legal refname and a string
/// `is_abbreviated_object_id` would accept as a sha abbreviation. Git's
/// own revision disambiguation always resolves a name like this as a
/// *ref* first (with no ambiguity warning), never as a sha prefix — so a
/// gate that decides "is this a sha" purely from the input's shape cannot
/// tell it apart from a genuine abbreviation, and would wrongly let it
/// take `materialize_allocation`'s retain fast-path, which resolves
/// *locally* against the mirror and never asks origin. This asserts
/// `allocate(dest, "cafe")` still follows the bare upstream's current
/// `cafe` tip rather than the mirror's stale local label — the same
/// contract `allocate_with_refname_follows_advanced_bare_upstream` pins
/// for `"master"`, here with an input shape that could slip past a
/// shape-only check.
#[test]
fn allocate_with_hex_shaped_branch_name_follows_advanced_bare_upstream() {
    let tmp = tempdir().unwrap();

    // 1) Bare upstream at sha-A, plus a second branch named `cafe` —
    //    itself hex, and also a legal branch name.
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    run_git(
        &bare,
        &["update-ref", "refs/heads/cafe", "refs/heads/master"],
    );

    // 2) Pool bootstrapped against `master`, then pulls `cafe` in too —
    //    the mirror's local `refs/heads/cafe` now points at sha-A.
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master"))
        .expect("template init must succeed");
    let cafe_sha = pool.ensure_branch("cafe").expect("ensure_branch(cafe)");
    assert_eq!(cafe_sha.as_str(), sha_a);

    // 3) Advance the bare's `cafe` branch to sha-B *without* touching the
    //    pool — the mirror's local `cafe` label is now stale.
    let sha_b = advance_bare_one_commit(&bare, &sha_a, "cafe contents\n");
    assert_ne!(sha_a, sha_b);
    run_git(&bare, &["update-ref", "refs/heads/cafe", &sha_b]);

    // 4) Ask the pool for "cafe". A shape-only sha gate would see valid
    //    hex and let this take the retain fast-path, which resolves
    //    `"cafe"` against the mirror's own (stale) `refs/heads/cafe` and
    //    never asks origin.
    let dest = tmp.path().join("clone-cafe");
    let result = pool.allocate(&dest, "cafe");

    // 5) Must succeed and check out the *current* bare cafe (sha-B), not
    //    the mirror's stale local cafe (sha-A).
    let clone =
        result.expect("allocate(dest, \"cafe\") must succeed against an advanced bare upstream");
    let head_on_dest = git_stdout(&dest, &["rev-parse", "HEAD"]);
    assert_eq!(
        head_on_dest, sha_b,
        "clone must follow the bare upstream's current cafe (sha-B), \
         not the mirror's stale local cafe (sha-A); HEAD={head_on_dest}, \
         sha_a={sha_a}, sha_b={sha_b}"
    );
    drop(clone);
}

/// `ensure_branch` answers "what does this branch point to right now" from
/// origin, never from the mirror's own branch label. The label is bookkeeping
/// the pool keeps present but does not keep current, so once upstream
/// advances it goes stale — and handing it back would be exactly the
/// stale-and-wrong answer the mirror design rules out.
#[test]
fn ensure_branch_reports_the_upstream_tip_after_upstream_advances() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let repo = Pool::open(tmp.path().join("pool")).repo("r");
    repo.init(bare.to_str().unwrap(), Some("master")).unwrap();

    let sha_b = advance_bare_one_commit(&bare, &sha_a, "advanced\n");

    let got = repo.ensure_branch("master").unwrap();
    assert_eq!(
        got.as_str(),
        sha_b,
        "ensure_branch must report upstream's current tip"
    );
}

/// Re-running `init` on an existing pool is how a caller re-ensures its
/// branch, so it carries the same contract as `ensure_branch`: the sha it
/// returns is upstream's current tip, not the tip the mirror was built at.
#[test]
fn init_on_an_existing_pool_reports_the_upstream_tip() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let repo = Pool::open(tmp.path().join("pool")).repo("r");
    repo.init(bare.to_str().unwrap(), Some("master")).unwrap();

    let sha_b = advance_bare_one_commit(&bare, &sha_a, "advanced\n");

    let got = repo.init(bare.to_str().unwrap(), Some("master")).unwrap();
    assert_eq!(
        got.as_str(),
        sha_b,
        "re-init must report upstream's current tip"
    );
}

/// A branch deleted upstream has no current tip, so `ensure_branch` reports
/// an error rather than the last tip the mirror happened to record for it.
#[test]
fn ensure_branch_errors_for_a_branch_deleted_upstream() {
    let tmp = tempdir().unwrap();
    let (bare, _sha_a) = make_bare_with_initial_commit(tmp.path());
    run_git(
        &bare,
        &["update-ref", "refs/heads/doomed", "refs/heads/master"],
    );
    let repo = Pool::open(tmp.path().join("pool")).repo("r");
    repo.init(bare.to_str().unwrap(), Some("master")).unwrap();
    repo.ensure_branch("doomed").unwrap();

    run_git(&bare, &["update-ref", "-d", "refs/heads/doomed"]);

    let err = repo
        .ensure_branch("doomed")
        .expect_err("a branch gone upstream must not resolve to a stale label");
    assert!(
        matches!(err, clone_pool::CloneError::UnresolvableRef { .. }),
        "a branch gone upstream is permanently unresolvable, not a transient failure: {err:?}"
    );
}

/// Build the ambiguous case: the pool is initialized at `sha_a`, and origin
/// then gains a branch whose *name* is `sha_a`'s first eight hex digits but
/// which points at a different commit, `sha_b`. The mirror has never seen
/// that branch. Returns the pool, the branch name, and `sha_b`.
fn pool_with_upstream_only_hex_branch(root: &Path) -> (clone_pool::RepoPool, String, String) {
    let (bare, sha_a) = make_bare_with_initial_commit(root);
    let repo = Pool::open(root.join("pool")).repo("r");
    repo.init(bare.to_str().unwrap(), Some("master")).unwrap();
    let sha_b = advance_bare_one_commit(&bare, &sha_a, "b\n");
    let name = sha_a[..8].to_string();
    run_git(
        &bare,
        &["update-ref", &format!("refs/heads/{name}"), &sha_b],
    );
    (repo, name, sha_b)
}

/// A short hex string that origin advertises as a branch is that branch,
/// whatever the mirror happens to hold: git resolves refs before sha
/// prefixes, and the mirror not knowing the branch yet does not make the
/// input a sha. A fresh-clone allocation must land on the branch's tip.
#[test]
fn allocate_by_an_upstream_only_hex_branch_name_follows_the_branch_fresh() {
    let tmp = tempdir().unwrap();
    let (repo, name, sha_b) = pool_with_upstream_only_hex_branch(tmp.path());

    let dest = tmp.path().join("clone");
    let _clone = repo.allocate(&dest, &name).unwrap();

    assert_eq!(git_stdout(&dest, &["rev-parse", "HEAD"]), sha_b);
}

/// The same precedence holds when the allocation reuses a recycled slot,
/// which takes a different path through `allocate`.
#[test]
fn allocate_by_an_upstream_only_hex_branch_name_follows_the_branch_recycled() {
    let tmp = tempdir().unwrap();
    let (repo, name, sha_b) = pool_with_upstream_only_hex_branch(tmp.path());
    let warm = tmp.path().join("warm");
    repo.allocate(&warm, "master").unwrap().release().unwrap();
    assert_eq!(
        repo.recycled_slot_count().unwrap(),
        1,
        "fixture needs a recycled slot"
    );

    let dest = tmp.path().join("clone");
    let _clone = repo.allocate(&dest, &name).unwrap();

    assert_eq!(git_stdout(&dest, &["rev-parse", "HEAD"]), sha_b);
}

/// An origin can be complete on one branch and shallow on another, so a
/// successful `init` does not make every later fetch from it complete. Here
/// origin holds `main` in full but `topic` only down to a shallow boundary
/// that skips one commit. Landing `topic` must be refused rather than
/// import a history the mirror cannot walk — which `retain_borrowed` and
/// `reachable` would then report as held.
#[test]
fn a_branch_origin_holds_only_shallowly_is_refused() {
    let tmp = tempdir().unwrap();
    // History A—B—C—D: `main` at A, `topic` at D.
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    run_git(&work, &["init", "-q", "-b", "main"]);
    for name in ["A", "B", "C", "D"] {
        run_git(
            &work,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                name,
            ],
        );
        if name == "A" {
            run_git(&work, &["branch", "main-at-a"]);
        }
    }
    run_git(&work, &["branch", "-f", "topic", "HEAD"]);
    run_git(&work, &["checkout", "-q", "main-at-a"]);
    run_git(&work, &["branch", "-f", "main", "main-at-a"]);
    // Origin: `topic` at depth two (D and C, C shallow), then `main` (A).
    let origin = tmp.path().join("origin.git");
    run_git(
        tmp.path(),
        &[
            "clone",
            "-q",
            "--bare",
            "--depth",
            "2",
            "--branch",
            "topic",
            &format!("file://{}", work.display()),
            origin.to_str().unwrap(),
        ],
    );
    run_git(
        &origin,
        &["fetch", "-q", work.to_str().unwrap(), "main:main"],
    );
    let d = git_stdout(&origin, &["rev-parse", "refs/heads/topic"]);

    let repo = Pool::open(tmp.path().join("pool")).repo("r");
    repo.init(origin.to_str().unwrap(), Some("main")).unwrap();

    assert!(
        repo.ensure_branch("topic").is_err(),
        "a branch whose history origin cannot supply must not land"
    );
    assert!(
        !repo
            .retain_borrowed("job", &clone_pool::Sha::new(d))
            .unwrap_or(false),
        "nothing incomplete may be borrowed afterwards"
    );
}

/// A pool opened through a relative path fetches like any other: the
/// quarantine's object directories are handed to git as paths that do not
/// depend on the directory git runs in.
#[test]
fn a_pool_opened_through_a_relative_path_fetches() {
    let base = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(base.path());
    let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
    let pool = base.path().canonicalize().unwrap().join("pool");
    let relative = relative_path(&cwd, &pool);
    assert!(relative.is_relative(), "fixture: the pool path is relative");
    let repo = Pool::open(&relative).repo("r");
    repo.init(bare.to_str().unwrap(), Some("master")).unwrap();

    let sha_b = advance_bare_one_commit(&bare, &sha_a, "b\n");

    assert_eq!(repo.ensure_branch("master").unwrap().as_str(), sha_b);
}

/// `to` expressed relative to `from`, climbing out of `from` with `..` as far
/// as needed, so it works when the two share no prefix but the root (e.g. a
/// `CARGO_TARGET_DIR` outside the repository). Both must be absolute,
/// symlink-free paths.
fn relative_path(from: &Path, to: &Path) -> PathBuf {
    let from: Vec<_> = from.components().collect();
    let to: Vec<_> = to.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in common..from.len() {
        out.push("..");
    }
    out.extend(&to[common..]);
    out
}
