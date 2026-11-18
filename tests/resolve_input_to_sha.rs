//! End-to-end coverage of `resolve_input_to_sha`'s contract (Shape A),
//! exercised through the public `Pool::allocate` surface against real
//! local-path bare git repos.
//!
//! Each test sets up a real bare upstream, bootstraps a pool against it,
//! optionally manipulates the bare (advancing master, creating tags,
//! authoring orphan commits, etc.) using only git plumbing, and then
//! calls `Pool::allocate` to drive the resolver. Asserts on the final
//! clone's HEAD plus, where load-bearing, on the absence of FETCH_HEAD
//! writes (the race-immunity property that distinguishes Shape A from
//! prior FETCH_HEAD-based shapes).
//!
//! No mocking: every git invocation is the real `git` binary. The
//! `make_bare_with_initial_commit` / `advance_bare_one_commit` helpers
//! mirror the pattern used in the existing regression-test files.

use clone_pool::Pool;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Barrier};
use std::thread;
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
/// through the clone-pool API. Returns the new sha.
fn advance_bare_one_commit(bare: &Path, parent_sha: &str, blob_contents: &str) -> String {
    use std::io::Write;
    let mut child = Command::new("git")
        .args(["hash-object", "-w", "--stdin"])
        .current_dir(bare)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(blob_contents.as_bytes())
        .unwrap();
    let blob_out = child.wait_with_output().unwrap();
    assert!(blob_out.status.success());
    let blob_sha = String::from_utf8_lossy(&blob_out.stdout).trim().to_string();

    let mut tree_child = Command::new("git")
        .args(["mktree"])
        .current_dir(bare)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        let entry = format!("100644 blob {blob_sha}\tNEW.txt\n");
        tree_child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(entry.as_bytes())
            .unwrap();
    }
    let tree_out = tree_child.wait_with_output().unwrap();
    assert!(tree_out.status.success());
    let tree_sha = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();

    let commit_out = Command::new("git")
        .args(["commit-tree", &tree_sha, "-p", parent_sha, "-m", "advance"])
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .current_dir(bare)
        .output()
        .unwrap();
    assert!(commit_out.status.success());
    let new_sha = String::from_utf8_lossy(&commit_out.stdout)
        .trim()
        .to_string();

    run_git(
        bare,
        &["update-ref", "refs/heads/master", &new_sha, parent_sha],
    );
    new_sha
}

// ---- 1. refname_with_up_to_date_local_ref_returns_origin_sha --------

/// Happy path: pool initialized at sha-A, bare unchanged. Allocate
/// with the refname `"master"` resolves to sha-A.
#[test]
fn refname_with_up_to_date_local_ref_returns_origin_sha() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();

    let dest = tmp.path().join("clone-master");
    let clone = pool.allocate(&dest, "master").unwrap();
    let head = git_stdout(&dest, &["rev-parse", "HEAD"]);
    assert_eq!(head, sha_a);
    drop(clone);
}

// ---- 3. sha_input_already_in_template_no_fetch ----------------------

/// Sha-input fast path: pool initialized at sha-A; allocate with sha-A
/// must succeed without a sha-direct fetch (it's already in the
/// template ODB). Verified by asserting that the template's FETCH_HEAD
/// file is not touched during the allocate call: `resolve_input_to_sha`
/// uses `--no-write-fetch-head` on every fetch it does perform, so the
/// only way FETCH_HEAD would appear is if a fetch ran at all. Combined
/// with the resolver's "no fetch if has_commit" branch, this gives us a
/// crisp "no-fetch" check without needing instrumentation.
///
/// (Note: the initial bootstrap clone may itself write FETCH_HEAD as
/// part of the template setup, so we snapshot the template's contents
/// *after* init and assert nothing changes during the allocate call.)
#[test]
fn sha_input_already_in_template_no_fetch() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();

    // Snapshot the template's FETCH_HEAD state (file may or may not
    // exist after init; either way, capture the baseline).
    let template = pool.source_path();
    let fetch_head = template.join("FETCH_HEAD");
    let baseline_mtime = fetch_head.metadata().ok().and_then(|m| m.modified().ok());
    let baseline_size = fetch_head.metadata().ok().map(|m| m.len());

    let dest = tmp.path().join("clone-a");
    let clone = pool.allocate(&dest, &sha_a).unwrap();
    let head = git_stdout(&dest, &["rev-parse", "HEAD"]);
    assert_eq!(head, sha_a);

    // FETCH_HEAD must not have been touched by the resolver. The
    // resolver uses `--no-write-fetch-head` on any fetch it does run;
    // since sha-A is already in template ODB, no fetch should fire at
    // all. If either mtime or size changed (or the file appeared where
    // it wasn't before), that's evidence of a stray fetch.
    let post_mtime = fetch_head.metadata().ok().and_then(|m| m.modified().ok());
    let post_size = fetch_head.metadata().ok().map(|m| m.len());
    assert_eq!(
        baseline_mtime, post_mtime,
        "FETCH_HEAD mtime must not change when sha is already in template ODB"
    );
    assert_eq!(
        baseline_size, post_size,
        "FETCH_HEAD size must not change when sha is already in template ODB"
    );

    drop(clone);
}

// ---- 4. sha_input_in_bare_but_not_template_fetches_into_template ----

/// Pool initialized at sha-A; bare advances to sha-B; allocate with
/// sha-B (the sha, not "master") must succeed even though the template
/// has never been refreshed via "master". The resolver's "treat as
/// sha → sha-direct fetch from origin" path lands sha-B in the
/// template ODB.
#[test]
fn sha_input_in_bare_but_not_template_fetches_into_template() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();

    let sha_b = advance_bare_one_commit(&bare, &sha_a, "new\n");
    assert_ne!(sha_a, sha_b);

    let dest = tmp.path().join("clone-b");
    let clone = pool
        .allocate(&dest, &sha_b)
        .expect("sha-direct allocate must succeed by fetching sha-B from origin");
    let head = git_stdout(&dest, &["rev-parse", "HEAD"]);
    assert_eq!(head, sha_b);
    drop(clone);
}

// ---- 5. refname_matching_tag_resolves_to_tag_sha --------------------

/// A lightweight tag advertised by origin must resolve to the commit
/// it points at. `git ls-remote origin v1.0` returns
/// `<commit-sha>\trefs/tags/v1.0` for lightweight tags (the tag ref
/// points directly at a commit object), so the resolver's first-match
/// rule picks the commit sha.
#[test]
fn refname_matching_tag_resolves_to_tag_sha() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();

    // Create a lightweight tag pointing at sha-A on the bare.
    run_git(&bare, &["update-ref", "refs/tags/v1.0", &sha_a]);

    let dest = tmp.path().join("clone-tag");
    let clone = pool.allocate(&dest, "v1.0").unwrap();
    let head = git_stdout(&dest, &["rev-parse", "HEAD"]);
    assert_eq!(head, sha_a, "lightweight tag must resolve to tagged commit");
    drop(clone);
}

// ---- 6. refname_matching_annotated_tag_resolves_to_target_commit ----

/// An annotated tag advertised by origin must resolve to the *commit*
/// the tag points at, not the tag object's own sha. `git ls-remote
/// origin v1.1 v1.1^{}` reports two lines for annotated tags — one
/// for the tag object (refs/tags/v1.1) and one for the dereferenced
/// commit (refs/tags/v1.1^{}). The resolver prefers the `^{}` entry.
#[test]
fn refname_matching_annotated_tag_resolves_to_target_commit_sha() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();

    // Build an annotated tag in a working clone of the bare, then push.
    let work = tmp.path().join("tag-author");
    run_git(
        Path::new(tmp.path()),
        &["clone", bare.to_str().unwrap(), work.to_str().unwrap()],
    );
    run_git(&work, &["config", "user.email", "test@example.com"]);
    run_git(&work, &["config", "user.name", "Test"]);
    run_git(&work, &["tag", "-a", "v1.1", "-m", "annotated"]);
    run_git(&work, &["push", "origin", "v1.1"]);

    let dest = tmp.path().join("clone-annotated-tag");
    let clone = pool.allocate(&dest, "v1.1").unwrap();
    let head = git_stdout(&dest, &["rev-parse", "HEAD"]);
    assert_eq!(
        head, sha_a,
        "annotated tag must dereference to the commit it points at, \
         not the tag object's own sha"
    );
    drop(clone);
}

// ---- 7. nonexistent_refname_errors_cleanly --------------------------

/// A refname that isn't advertised by origin and isn't a valid sha
/// must surface a clear error mentioning the input string.
#[test]
fn nonexistent_refname_errors_cleanly() {
    let tmp = tempdir().unwrap();
    let (bare, _sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();

    let dest = tmp.path().join("clone-bogus");
    let err = pool
        .allocate(&dest, "does-not-exist")
        .expect_err("allocate must fail for an unadvertised, non-sha refname");
    let msg = err.to_string();
    assert!(
        msg.contains("does-not-exist"),
        "error must name the bad input; got: {msg}"
    );
}

// ---- 8. nonexistent_sha_errors_cleanly ------------------------------

/// A 40-hex sha that doesn't correspond to any commit on origin (nor
/// anywhere reachable) must surface a clear error mentioning the
/// input sha.
#[test]
fn nonexistent_sha_errors_cleanly() {
    let tmp = tempdir().unwrap();
    let (bare, _sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();

    let bogus_sha = "0123456789abcdef0123456789abcdef01234567";
    let dest = tmp.path().join("clone-bogus-sha");
    let err = pool
        .allocate(&dest, bogus_sha)
        .expect_err("allocate must fail for a sha that doesn't exist anywhere");
    let msg = err.to_string();
    assert!(
        msg.contains(bogus_sha),
        "error must name the bad sha; got: {msg}"
    );
}

// ---- 9. head_as_input_resolves_to_origin_head_sha -------------------

/// `"HEAD"` is a refname advertised by origin (ls-remote reports it as
/// the symbolic HEAD's target sha). Allocate with `"HEAD"` must
/// resolve to whatever sha the bare's HEAD points at.
#[test]
fn head_as_input_resolves_to_origin_head_sha() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();

    // Advance the bare's master (and therefore HEAD) so we can tell
    // the test isn't passing by accident on an unchanged bare.
    let sha_b = advance_bare_one_commit(&bare, &sha_a, "head-advance\n");

    let dest = tmp.path().join("clone-head");
    let clone = pool.allocate(&dest, "HEAD").unwrap();
    let head = git_stdout(&dest, &["rev-parse", "HEAD"]);
    assert_eq!(
        head, sha_b,
        "'HEAD' as input must resolve to origin's current HEAD sha"
    );
    drop(clone);
}

// ---- 10. concurrent_resolve_same_input_returns_same_sha -------------

/// Concurrent allocators calling `allocate(_, "master")` against an
/// advanced bare must all resolve to the same sha (the bare's current
/// tip). This is the load-bearing concurrency test: a FETCH_HEAD-based
/// resolver would race here, with allocators potentially clobbering
/// each other's FETCH_HEAD and reading inconsistent shas. Shape A's
/// `--no-write-fetch-head` + sha-direct fetch is immune.
#[test]
fn concurrent_resolve_same_input_returns_same_sha() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();

    let sha_b = advance_bare_one_commit(&bare, &sha_a, "concurrent-master\n");

    const N: usize = 6;
    let barrier = Arc::new(Barrier::new(N));
    let pool = Arc::new(pool);
    let mut handles = Vec::with_capacity(N);
    for i in 0..N {
        let pool = Arc::clone(&pool);
        let barrier = Arc::clone(&barrier);
        let dest = tmp.path().join(format!("clone-{i}"));
        handles.push(thread::spawn(move || {
            barrier.wait();
            let clone = pool
                .allocate(&dest, "master")
                .expect("concurrent allocate must succeed");
            let head = git_stdout(&dest, &["rev-parse", "HEAD"]);
            (clone, head)
        }));
    }
    let mut clones = Vec::with_capacity(N);
    let mut heads = Vec::with_capacity(N);
    for h in handles {
        let (clone, head) = h.join().unwrap();
        clones.push(clone);
        heads.push(head);
    }
    for (i, head) in heads.iter().enumerate() {
        assert_eq!(
            head, &sha_b,
            "thread {i} resolved to {head}, expected {sha_b}"
        );
    }
    drop(clones);
}

// ---- 11. concurrent_resolve_different_inputs_no_interference --------

/// Two simultaneous allocators with different inputs (a refname and a
/// sha) must both succeed without cross-contamination. A FETCH_HEAD-
/// based resolver could have one thread's fetch-by-refname clobber the
/// other's fetch-by-sha and produce a wrong-sha checkout; Shape A
/// avoids this entirely.
#[test]
fn concurrent_resolve_different_inputs_no_interference() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();

    let sha_b = advance_bare_one_commit(&bare, &sha_a, "interleave\n");
    let pool = Arc::new(pool);
    let barrier = Arc::new(Barrier::new(2));

    let dest_master = tmp.path().join("clone-master");
    let dest_sha_a = tmp.path().join("clone-sha-a");
    let pool_for_master = Arc::clone(&pool);
    let pool_for_sha = Arc::clone(&pool);
    let barrier_for_master = Arc::clone(&barrier);
    let barrier_for_sha = Arc::clone(&barrier);
    let dest_master_clone = dest_master.clone();
    let dest_sha_a_clone = dest_sha_a.clone();

    let h_master = thread::spawn(move || {
        barrier_for_master.wait();
        let c = pool_for_master
            .allocate(&dest_master_clone, "master")
            .unwrap();
        let head = git_stdout(&dest_master_clone, &["rev-parse", "HEAD"]);
        (c, head)
    });
    let sha_a_for_thread = sha_a.clone();
    let h_sha = thread::spawn(move || {
        barrier_for_sha.wait();
        let c = pool_for_sha
            .allocate(&dest_sha_a_clone, &sha_a_for_thread)
            .unwrap();
        let head = git_stdout(&dest_sha_a_clone, &["rev-parse", "HEAD"]);
        (c, head)
    });

    let (clone_master, head_master) = h_master.join().unwrap();
    let (clone_sha, head_sha) = h_sha.join().unwrap();
    assert_eq!(head_master, sha_b, "master allocator must land at sha-B");
    assert_eq!(head_sha, sha_a, "sha-A allocator must land at sha-A");
    drop(clone_master);
    drop(clone_sha);
}

// ---- 12. refname_with_dirty_local_state_in_template ------------------

/// Belt-and-suspenders test for the race-immunity property.
///
/// Set up:
///   - Template's local refs/heads/master at sha-A (the original bug).
///   - Origin advanced to sha-B.
///   - Junk local branch refs in the template that could confuse a
///     less-careful resolver (e.g. a `refs/remotes/origin/master` at
///     sha-A, stale tags, etc.).
///
/// Shape A must still return sha-B because it consults origin (via
/// ls-remote) and doesn't read any local refs in the template.
#[test]
fn refname_input_with_dirty_local_state_in_template_succeeds() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();

    let sha_b = advance_bare_one_commit(&bare, &sha_a, "dirty\n");

    // Pollute the template with junk local refs that *could* fool a
    // local-only resolver into returning sha-A.
    let template = pool.source_path();
    // Stale junk branch at sha-A.
    run_git(&template, &["update-ref", "refs/heads/junk", &sha_a]);
    // Stale "remote tracking" ref at sha-A (mimicking a fetch that
    // happened before the bare advanced).
    run_git(
        &template,
        &["update-ref", "refs/remotes/origin/master", &sha_a],
    );
    // A tag named the same as the branch (worst case for refname
    // disambiguation).
    run_git(&template, &["update-ref", "refs/tags/master-tag", &sha_a]);

    let dest = tmp.path().join("clone-dirty");
    let clone = pool.allocate(&dest, "master").unwrap();
    let head = git_stdout(&dest, &["rev-parse", "HEAD"]);
    assert_eq!(
        head, sha_b,
        "Shape A must consult origin and return its sha-B, ignoring \
         stale local junk refs (head={head} sha_a={sha_a} sha_b={sha_b})"
    );
    drop(clone);
}

// ---- 13. fetch_does_not_write_FETCH_HEAD ----------------------------

/// Load-bearing race-immunity property of Shape A: every fetch the
/// resolver issues passes `--no-write-fetch-head`, so a concurrent
/// allocator running its own fetch in the same template cannot
/// clobber this one's FETCH_HEAD and read a wrong sha later. The
/// existing concurrent_* tests cover end-to-end correctness but they
/// don't actually inspect FETCH_HEAD, so a future regression that
/// dropped `--no-write-fetch-head` would still let those tests pass
/// in the (overwhelmingly common) case where both fetches happen to
/// land the same sha by coincidence of timing.
///
/// This test pins the property directly: snapshot FETCH_HEAD before
/// the resolver fetches, drive a fetch via the resolver (by
/// allocating against a sha that origin has but the template
/// doesn't), and assert FETCH_HEAD did not change.
#[test]
#[allow(non_snake_case)]
fn fetch_does_not_write_FETCH_HEAD() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();

    // Advance the bare to sha_b so the resolver has to actually fetch
    // (otherwise it short-circuits on "already in template ODB" and
    // FETCH_HEAD trivially doesn't change).
    let sha_b = advance_bare_one_commit(&bare, &sha_a, "fetch-head probe\n");
    assert_ne!(sha_a, sha_b);

    // Snapshot the template's FETCH_HEAD state immediately before
    // driving the resolver. The mirror build done by init may have
    // produced a FETCH_HEAD; capture mtime + size so we can detect any
    // write the resolver performs.
    let template = pool.source_path();
    let fetch_head = template.join("FETCH_HEAD");
    let existed_before = fetch_head.exists();
    let baseline_mtime = if existed_before {
        Some(std::fs::metadata(&fetch_head).unwrap().modified().unwrap())
    } else {
        None
    };
    let baseline_size = if existed_before {
        Some(std::fs::metadata(&fetch_head).unwrap().len())
    } else {
        None
    };

    // Drive a sha-direct fetch: input is a sha the template has never
    // seen, so the resolver must hit origin. `--no-write-fetch-head`
    // means FETCH_HEAD stays put.
    let dest = tmp.path().join("clone-probe");
    let clone = pool
        .allocate(&dest, &sha_b)
        .expect("allocate must succeed via sha-direct fetch");
    let head = git_stdout(&dest, &["rev-parse", "HEAD"]);
    assert_eq!(head, sha_b);

    // Assertion: FETCH_HEAD presence and contents are unchanged.
    let exists_after = fetch_head.exists();
    if existed_before {
        assert!(
            exists_after,
            "FETCH_HEAD existed before the fetch but is gone after; \
             something other than --no-write-fetch-head touched it"
        );
        let post_mtime = std::fs::metadata(&fetch_head).unwrap().modified().unwrap();
        let post_size = std::fs::metadata(&fetch_head).unwrap().len();
        assert_eq!(
            baseline_mtime.unwrap(),
            post_mtime,
            "FETCH_HEAD mtime changed; --no-write-fetch-head not effective"
        );
        assert_eq!(
            baseline_size.unwrap(),
            post_size,
            "FETCH_HEAD size changed; --no-write-fetch-head not effective"
        );
    } else {
        assert!(
            !exists_after,
            "FETCH_HEAD was created at {} despite --no-write-fetch-head",
            fetch_head.display()
        );
    }

    drop(clone);
}

// ---- unresolvable input is terminal, not retryable -------------------

/// A commit-ish that resolves nowhere — no advertised ref, not in the
/// template ODB, and not fetchable by sha (an abbreviated sha never is) —
/// is terminal. Retrying cannot conjure it, so it must surface as
/// `CloneError::UnresolvableRef` and report `is_retryable() == false`.
///
/// Classifying it as retryable makes a caller burn its retry budget and
/// then fail the activity *terminally*, which in a durable-execution host
/// poisons the whole scope instead of failing the one job that named a bad
/// ref.
#[test]
fn unresolvable_input_is_terminal_not_retryable() {
    let tmp = tempdir().unwrap();
    let (bare, _sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();

    let dest = tmp.path().join("clone-bad");
    let err = pool
        .allocate(&dest, "8f2e0f2")
        .expect_err("an unresolvable commit-ish must not allocate");

    assert!(
        !err.is_retryable(),
        "unresolvable input must be terminal, got retryable: {err:?}",
    );
    assert!(
        matches!(err, clone_pool::CloneError::UnresolvableRef { .. }),
        "expected UnresolvableRef, got {err:?}",
    );
}

/// The same contract, reached through the *recycled slot* arm of
/// `materialize_allocation` rather than the fresh-clone arm.
///
/// A pool in steady state almost never fresh-clones: the first
/// allocation's slot is returned to `clones/` on release and every
/// later allocation claims it. So the recycled arm — not the fresh one
/// — is the path a long-running consumer actually takes, and the
/// terminal verdict has to survive it. The control test above only
/// covers the fresh arm, which is why it stayed green while callers
/// were burning full retry budgets on refs that resolve nowhere.
#[test]
fn unresolvable_input_is_terminal_through_a_recycled_slot() {
    let tmp = tempdir().unwrap();
    let (bare, _sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();

    // Allocate and release once so `clones/` holds a recycled slot; the
    // next allocate then takes the RecycledSlot claim rather than
    // FreshClone.
    let first = tmp.path().join("clone-first");
    pool.allocate(&first, "master")
        .expect("first allocate must succeed")
        .release()
        .expect("release must return the slot to the pool");
    let recycled: Vec<_> = std::fs::read_dir(pool_root.join("myrepo").join("clones"))
        .expect("clones dir must exist after a release")
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(
        recycled.len(),
        1,
        "expected exactly one recycled slot to be available, got {recycled:?}"
    );

    let dest = tmp.path().join("clone-bad");
    let err = pool
        .allocate(&dest, "8f2e0f2")
        .expect_err("an unresolvable commit-ish must not allocate");

    assert!(
        !err.is_retryable(),
        "unresolvable input must stay terminal through the recycled-slot \
         path, got retryable: {err:?}",
    );
    assert!(
        matches!(err, clone_pool::CloneError::UnresolvableRef { .. }),
        "expected UnresolvableRef through the recycled-slot path, got {err:?}",
    );
}

// ---- abbreviated shas ------------------------------------------------

/// Build a bare upstream carrying two branches:
///
/// - `master` at one commit — the branch the pool seeds its template from;
/// - `research/world-categorical-likelihood` at a second commit whose
///   *parent* is the commit under test, so the target is reachable from a
///   ref but is not that ref's tip.
///
/// Returns `(bare, target_sha)`. Built entirely with plumbing
/// (`hash-object` / `mktree` / `commit-tree` / `update-ref`) so no working
/// tree, no config, and no commit hook is involved.
fn make_bare_with_commit_on_a_side_branch(root: &Path) -> (PathBuf, String) {
    let (bare, master_sha) = make_bare_with_initial_commit(root);
    // The commit under test: reachable from the side branch, not its tip.
    let target = advance_bare_one_commit_on(&bare, &master_sha, "target\n", None);
    // The side branch's tip, one commit past the target.
    let tip = advance_bare_one_commit_on(&bare, &target, "tip\n", None);
    run_git(
        &bare,
        &[
            "update-ref",
            "refs/heads/research/world-categorical-likelihood",
            &tip,
        ],
    );
    (bare, target)
}

/// Author one commit in `bare` on top of `parent_sha` with plumbing and
/// return its sha, optionally moving `branch` to it. Nothing is checked
/// out and no ref moves unless `branch` says so, so the commit is
/// reachable only from whatever the caller points at it.
fn advance_bare_one_commit_on(
    bare: &Path,
    parent_sha: &str,
    blob_contents: &str,
    branch: Option<&str>,
) -> String {
    use std::io::Write;
    let mut child = Command::new("git")
        .args(["hash-object", "-w", "--stdin"])
        .current_dir(bare)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(blob_contents.as_bytes())
        .unwrap();
    let blob_out = child.wait_with_output().unwrap();
    assert!(blob_out.status.success());
    let blob_sha = String::from_utf8_lossy(&blob_out.stdout).trim().to_string();

    let mut tree_child = Command::new("git")
        .args(["mktree"])
        .current_dir(bare)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        let entry = format!("100644 blob {blob_sha}\tSIDE.txt\n");
        tree_child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(entry.as_bytes())
            .unwrap();
    }
    let tree_out = tree_child.wait_with_output().unwrap();
    assert!(tree_out.status.success());
    let tree_sha = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();

    let commit_out = Command::new("git")
        .args(["commit-tree", &tree_sha, "-p", parent_sha, "-m", "side"])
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
    if let Some(branch) = branch {
        run_git(
            bare,
            &["update-ref", &format!("refs/heads/{branch}"), &new_sha],
        );
    }
    new_sha
}

/// Seed a pool whose template genuinely lacks everything but `master`.
///
/// The seed URL is a `file://` URL, not a bare path: git's local-clone
/// optimization hard-links the *entire* object store and silently ignores
/// `--depth`, which would hand the template every commit in the upstream
/// and make any "the template does not have this object" test vacuous.
fn pool_seeded_from(bare: &Path, pool_root: &Path) -> clone_pool::RepoPool {
    let pool = Pool::open(pool_root).repo("myrepo");
    pool.init(&format!("file://{}", bare.display()), Some("master"))
        .unwrap();
    pool
}

/// The production defect, end to end: a manager copies an abbreviated
/// commit id out of a document and uses it as a job's base. The commit is
/// live — reachable from a branch on origin — but it is on neither the
/// default branch nor any branch tip, and the pool's template was seeded
/// from `master` alone, so its object store has never seen it.
///
/// It must allocate, and the clone must sit on exactly that commit.
///
/// An abbreviation cannot be requested over the wire — git matches a
/// prefix against a local object store — so a resolver whose last resort
/// is `git fetch origin <abbrev>` reports `couldn't find remote ref`,
/// which is indistinguishable from the commit not existing at all.
#[test]
fn abbreviated_sha_reachable_from_a_non_default_branch_allocates() {
    let tmp = tempdir().unwrap();
    let (bare, target_sha) = make_bare_with_commit_on_a_side_branch(tmp.path());
    let pool = pool_seeded_from(&bare, &tmp.path().join("pool"));

    // The template must genuinely lack the commit, or the test proves
    // nothing about resolution.
    let template = pool.source_path();
    assert!(
        Command::new("git")
            .args(["cat-file", "-e", &target_sha])
            .current_dir(&template)
            .output()
            .unwrap()
            .status
            .code()
            != Some(0),
        "fixture is vacuous: the template already has {target_sha}",
    );

    let abbrev = &target_sha[..7];
    let dest = tmp.path().join("clone-abbrev");
    let clone = pool
        .allocate(&dest, abbrev)
        .unwrap_or_else(|e| panic!("allocating at abbreviated sha {abbrev} failed: {e}"));

    assert_eq!(
        git_stdout(&dest, &["rev-parse", "HEAD"]),
        target_sha,
        "the clone must sit on the commit the abbreviation names",
    );
    drop(clone);
}

/// `RepoPool::resolve` — the read-only resolver a caller uses to turn a
/// human-supplied refspec into a stable sha *before* it spends a clone
/// slot — must resolve the same abbreviation. A caller that validates a
/// job's base up front and allocates later needs both surfaces to agree,
/// or an abbreviation the pool can allocate is still rejected at the
/// boundary and never reaches `allocate` at all.
#[test]
fn resolve_reports_the_full_sha_for_an_abbreviated_sha_on_a_side_branch() {
    let tmp = tempdir().unwrap();
    let (bare, target_sha) = make_bare_with_commit_on_a_side_branch(tmp.path());
    let pool = pool_seeded_from(&bare, &tmp.path().join("pool"));

    let abbrev = &target_sha[..7];
    let resolved = pool
        .resolve(abbrev)
        .unwrap_or_else(|e| panic!("resolving abbreviated sha {abbrev} failed: {e}"));

    assert_eq!(
        resolved.as_str(),
        target_sha,
        "resolve must return the full sha the abbreviation names",
    );
}

/// The other half of the contract: an input that genuinely resolves
/// nowhere must fail with a message a manager can act on without a human.
/// It has to name the offending input (so the manager knows which field to
/// change), say what was already tried (so it does not retry the same
/// thing), and say what to supply instead.
#[test]
fn an_input_that_resolves_nowhere_says_what_to_supply_instead() {
    let tmp = tempdir().unwrap();
    let (bare, _target) = make_bare_with_commit_on_a_side_branch(tmp.path());
    let pool = pool_seeded_from(&bare, &tmp.path().join("pool"));

    let dest = tmp.path().join("clone-bad");
    let err = pool
        .allocate(&dest, "8f2e0f2")
        .expect_err("an unresolvable commit-ish must not allocate");

    assert!(
        !err.is_retryable(),
        "unresolvable input must be terminal, got retryable: {err:?}",
    );
    let msg = err.to_string();
    assert!(
        msg.contains("8f2e0f2"),
        "the message must name the offending input; got: {msg}",
    );
    assert!(
        msg.contains("branches and tags origin"),
        "the message must say origin's refs were swept, so a manager knows a \
         plain retry is pointless; got: {msg}",
    );
    assert!(
        msg.contains("Supply a branch name, a tag, or a full commit SHA"),
        "the message must state the correction to make; got: {msg}",
    );
}

/// `resolve` reports "this name resolves nowhere" as the terminal
/// `UnresolvableRef` only once origin has actually answered. When origin
/// cannot be asked — here it has become unreachable — the same miss is a
/// retryable error, because a later attempt may well succeed.
#[test]
fn resolve_with_an_unreachable_origin_is_retryable_not_unresolvable() {
    let tmp = tempdir().unwrap();
    let (bare, _) = make_bare_with_initial_commit(tmp.path());
    let pool = Pool::open(tmp.path().join("pool")).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();
    std::fs::rename(&bare, tmp.path().join("moved-away.git")).unwrap();

    let err = pool
        .resolve("never-local")
        .expect_err("an unknown name with no reachable origin cannot resolve");

    assert!(
        err.is_retryable(),
        "an unreachable origin is not proof the name is absent: {err:?}"
    );
}

/// A malformed repository config is an operational fault, not an answer:
/// it must not be mistaken for "no origin configured" and reported as the
/// terminal `UnresolvableRef`.
#[test]
fn resolve_with_a_malformed_mirror_config_is_retryable_not_unresolvable() {
    let tmp = tempdir().unwrap();
    let (bare, _) = make_bare_with_initial_commit(tmp.path());
    let pool = Pool::open(tmp.path().join("pool")).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();
    let config = pool.source_path().join("config");
    let mut text = std::fs::read_to_string(&config).unwrap();
    text.push_str("[[[ not a config line\n");
    std::fs::write(&config, text).unwrap();

    let err = pool
        .resolve("never-local")
        .expect_err("nothing resolves against a mirror git cannot read");

    assert!(
        err.is_retryable(),
        "a malformed config is not proof the name is absent: {err:?}"
    );
}

/// The sweep that resolves an abbreviated sha fetches origin's branches for
/// their objects only; it writes no ref in the mirror. A sweep that also
/// advanced `refs/remotes/origin/*` would contend for those refs' locks with
/// every concurrent sweep — `cannot lock ref` — and fail a resolution that
/// has nothing to do with them.
#[test]
fn resolving_an_abbreviated_sha_moves_no_ref_in_the_mirror() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool = Pool::open(tmp.path().join("pool")).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();
    let mirror = pool.source_path();
    let refs_before = git_stdout(&mirror, &["for-each-ref"]);

    // Advance upstream, then resolve the new tip by abbreviation — only the
    // sweep can find it.
    let sha_b = advance_bare_one_commit(&bare, &sha_a, "b\n");
    let got = pool.resolve(&sha_b[..12]).unwrap();

    assert_eq!(got.as_str(), sha_b);
    assert_eq!(
        git_stdout(&mirror, &["for-each-ref"]),
        refs_before,
        "the sweep must land objects without moving any ref"
    );
}

/// Put a new commit on `bare` at `refname` only, leaving `master` where it
/// was. Returns the commit's sha.
fn commit_only_at(bare: &Path, parent_sha: &str, refname: &str, contents: &str) -> String {
    let sha = advance_bare_one_commit(bare, parent_sha, contents);
    run_git(bare, &["update-ref", refname, &sha]);
    run_git(bare, &["update-ref", "refs/heads/master", parent_sha]);
    sha
}

/// A name resolves to the ref with exactly that name, never to one that
/// merely ends in it. Origin has `team/foo` but no `foo`, so `foo` names
/// nothing — `git ls-remote` would tail-match `refs/heads/team/foo`, and
/// taking that match would hand back another branch's commit.
#[test]
fn a_name_does_not_resolve_to_a_ref_that_only_ends_in_it() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool = Pool::open(tmp.path().join("pool")).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();
    commit_only_at(&bare, &sha_a, "refs/heads/team/foo", "team foo\n");

    let err = pool.resolve("foo").expect_err("no ref is named foo");
    assert!(
        matches!(err, clone_pool::CloneError::UnresolvableRef { .. }),
        "{err:?}"
    );
    let alloc = pool.allocate(&tmp.path().join("clone"), "foo");
    assert!(alloc.is_err(), "allocate must not land on team/foo either");
}

/// A full sha origin serves only through a ref outside its branches and
/// tags — a pull-request head, say — still resolves: a full object id can
/// be fetched directly, so `resolve` asks for it before sweeping.
#[test]
fn a_full_sha_reachable_only_from_a_non_branch_ref_resolves() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool = Pool::open(tmp.path().join("pool")).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();
    let sha_pr = commit_only_at(&bare, &sha_a, "refs/pull/1/head", "pr\n");

    let got = pool.resolve(&sha_pr).unwrap();
    assert_eq!(got.as_str(), sha_pr);
}

/// Git resolves a name under `refs/` too — `pull/1/head` is
/// `refs/pull/1/head` — so a forge-style name for a ref outside branches
/// and tags resolves exactly as it does in `git fetch`.
#[test]
fn a_name_resolves_to_the_ref_git_finds_under_refs() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool = Pool::open(tmp.path().join("pool")).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();
    let sha_pr = commit_only_at(&bare, &sha_a, "refs/pull/1/head", "pr\n");

    assert_eq!(pool.resolve("pull/1/head").unwrap().as_str(), sha_pr);
    let dest = tmp.path().join("clone");
    let _clone = pool.allocate(&dest, "pull/1/head").unwrap();
    assert_eq!(git_stdout(&dest, &["rev-parse", "HEAD"]), sha_pr);
}

/// Loose objects in `mirror`'s store — ones outside any pack.
fn loose_objects(mirror: &Path) -> Vec<String> {
    let objects = mirror.join("objects");
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&objects).unwrap().filter_map(|e| e.ok()) {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.len() == 2 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
            for obj in std::fs::read_dir(entry.path())
                .unwrap()
                .filter_map(|e| e.ok())
            {
                found.push(format!("{name}{}", obj.file_name().to_string_lossy()));
            }
        }
    }
    found
}

/// Every fetch into the mirror lands as one pack, never as loose objects.
/// git writes a pack under a temporary name and renames it only once it is
/// complete, so a fetch killed partway — a full disk, a timeout — leaves
/// nothing; loose objects are written one at a time, commits first, so the
/// same interruption would leave a commit whose tree or blobs never
/// arrived. Covered here: the mirror build, a branch landed by
/// `ensure_branch`, a full sha and an abbreviated one resolved from origin.
#[test]
fn every_fetch_into_the_mirror_lands_as_a_pack() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool = Pool::open(tmp.path().join("pool")).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();
    let mirror = pool.source_path();
    assert_eq!(
        loose_objects(&mirror),
        Vec::<String>::new(),
        "after the mirror build"
    );

    let tip = advance_bare_one_commit(&bare, &sha_a, "b\n");
    assert_eq!(pool.ensure_branch("master").unwrap().as_str(), tip);
    assert_eq!(
        loose_objects(&mirror),
        Vec::<String>::new(),
        "after ensure_branch"
    );

    let full = commit_only_at(&bare, &tip, "refs/heads/other", "c\n");
    assert_eq!(pool.resolve(&full).unwrap().as_str(), full);
    assert_eq!(
        loose_objects(&mirror),
        Vec::<String>::new(),
        "after resolving a full sha"
    );

    let abbrev = commit_only_at(&bare, &tip, "refs/heads/another", "d\n");
    assert_eq!(pool.resolve(&abbrev[..12]).unwrap().as_str(), abbrev);
    assert_eq!(
        loose_objects(&mirror),
        Vec::<String>::new(),
        "after the sweep"
    );
}

/// A handle bound to another source ([`RepoPool::with_upstream`]) lands what
/// it fetches into the shared mirror through the same quarantine: a branch
/// tip, a full sha and an abbreviated one resolved from the bound source all
/// arrive as packs, never as loose objects.
#[test]
fn a_bound_handle_lands_its_fetches_as_packs_too() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool = Pool::open(tmp.path().join("pool")).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();
    let mirror = pool.source_path();

    // A second source sharing the first commit, then going its own way.
    let other = tmp.path().join("other.git");
    run_git(
        tmp.path(),
        &[
            "clone",
            "--bare",
            "--quiet",
            bare.to_str().unwrap(),
            other.to_str().unwrap(),
        ],
    );
    let bound = pool.clone().with_upstream(other.to_str().unwrap());

    let tip = advance_bare_one_commit(&other, &sha_a, "bound tip\n");
    assert_eq!(bound.resolve("master").unwrap().as_str(), tip);
    assert_eq!(
        loose_objects(&mirror),
        Vec::<String>::new(),
        "after a bound branch"
    );

    let full = commit_only_at(&other, &tip, "refs/heads/full", "bound full\n");
    assert_eq!(bound.resolve(&full).unwrap().as_str(), full);
    assert_eq!(
        loose_objects(&mirror),
        Vec::<String>::new(),
        "after a bound full sha"
    );

    let abbrev = commit_only_at(&other, &tip, "refs/heads/abbrev", "bound abbrev\n");
    assert_eq!(bound.resolve(&abbrev[..12]).unwrap().as_str(), abbrev);
    assert_eq!(
        loose_objects(&mirror),
        Vec::<String>::new(),
        "after a bound sweep"
    );
}

/// The mirror never runs git's automatic maintenance. Maintenance writes
/// working files (`maintenance.lock`, bitmap scratch files) inside the
/// object store, and fresh clones copy that store with hardlinks while
/// other work runs: a file that appears or changes mid-copy fails the clone.
#[test]
fn the_mirror_has_automatic_maintenance_off() {
    let tmp = tempdir().unwrap();
    let (bare, _) = make_bare_with_initial_commit(tmp.path());
    let pool = Pool::open(tmp.path().join("pool")).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();

    assert_eq!(
        git_stdout(
            &pool.source_path(),
            &["config", "--get", "maintenance.auto"]
        ),
        "false"
    );
}

/// A quarantine whose owner is gone — its lock free, as after a crash — is
/// removed by the next fetch into the mirror, so crashes do not leak disk.
#[test]
fn a_quarantine_left_by_a_dead_owner_is_swept() {
    let tmp = tempdir().unwrap();
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool = Pool::open(tmp.path().join("pool")).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master")).unwrap();
    let stale = pool.source_path().join("clone-pool-incoming").join("stale");
    std::fs::create_dir_all(stale.join("pack")).unwrap();
    std::fs::write(stale.join("owner.lock"), b"").unwrap();
    std::fs::write(stale.join("pack").join("tmp_pack_left"), b"junk").unwrap();

    let tip = advance_bare_one_commit(&bare, &sha_a, "b\n");
    assert_eq!(pool.resolve(&tip).unwrap().as_str(), tip);

    assert!(!stale.exists(), "the stale quarantine is swept");
}
