//! Focused, *deterministic* contract tests that complement the randomized
//! fuzz loops (`fuzz_concurrent` / `fuzz_sequential`) with **exact**
//! oracles for behaviors the random tests can only assert loosely or
//! cannot reach in-process:
//!
//!   1. anchor misrouting — releasing a clone into a pool with a
//!      *divergent* anchor is rejected (the headline safety property; the
//!      randomized harness can't reach it because its repos share an
//!      upstream, hence the same anchor).
//!   2. the push compare-and-swap state machine — every `PushOutcome` /
//!      `RemotePushOutcome` variant is asserted exactly for a known
//!      upstream state. (The same APIs run under contention in
//!      `fuzz_concurrent`, but there outcomes can only be *tolerated*,
//!      since they're not predictable across racing threads.)
//!   3. retain survives `release` — a commit authored on a clone is
//!      recoverable via `allocate` after the clone is released and the
//!      pool cleaned, i.e. from the retain repo alone.

mod common;

use std::path::{Path, PathBuf};

use clone_pool::{Pool, PushOutcome, RemotePushOutcome};

use common::{add_and_commit, git, Harness, MERGE_TARGET, REPO_NAMES};

// ---------------------------------------------------------------------------
// 1. Anchor misrouting rejection
// ---------------------------------------------------------------------------

/// Build a bare upstream with a single root commit whose content is unique
/// to `name`, so two such upstreams share no commits (divergent anchors).
fn build_divergent_upstream(base: &Path, name: &str) -> PathBuf {
    let up = base.join(format!("{name}.git"));
    git(
        base,
        &["init", "-q", "--bare", "-b", "main", up.to_str().unwrap()],
    );
    let work = base.join(format!("{name}-work"));
    git(
        base,
        &["clone", "-q", up.to_str().unwrap(), work.to_str().unwrap()],
    );
    std::fs::write(work.join("ROOT"), format!("root for {name}\n")).unwrap();
    add_and_commit(&work, &format!("{name} root commit"));
    git(&work, &["push", "-q", "origin", "main"]);
    up
}

#[test]
fn anchor_rejects_release_into_wrong_pool() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();
    let work = base.join("work");
    std::fs::create_dir_all(&work).unwrap();

    let up_a = build_divergent_upstream(base, "upA");
    let up_b = build_divergent_upstream(base, "upB");

    let ra = Pool::open(base.join("poolA")).repo("r");
    let rb = Pool::open(base.join("poolB")).repo("r");
    ra.init(up_a.to_str().unwrap(), Some("main")).unwrap();
    rb.init(up_b.to_str().unwrap(), Some("main")).unwrap();
    let anchor_a = ra.resolve("main").unwrap();
    let anchor_b = rb.resolve("main").unwrap();
    assert_ne!(
        anchor_a, anchor_b,
        "divergent upstreams must yield different anchors"
    );

    // Establish pool B's anchor (it's set on the first allocate) so the
    // release-time anchor guard is active for pool B.
    rb.allocate(&work.join("b0"), &anchor_b)
        .unwrap()
        .release()
        .unwrap();

    // Allocate a clone from pool A (establishes A's anchor too).
    let ca = ra.allocate(&work.join("a0"), &anchor_a).unwrap();
    assert!(ca.has_commit(&anchor_a).unwrap());
    assert!(
        !ca.has_commit(&anchor_b).unwrap(),
        "pool A's clone must not contain pool B's anchor"
    );

    // Misroute: a handle pointing pool A's clone dir at pool B's repo.
    // Releasing it must be rejected — the clone lacks B's anchor.
    let misrouted = clone_pool::testing::allocated_clone_for_tests(
        ca.path().to_path_buf(),
        rb.root().to_path_buf(),
    );
    let err = misrouted
        .release()
        .expect_err("release into the wrong pool must be rejected");
    assert!(
        err.to_string().contains("anchor"),
        "rejection should cite the anchor guard; got: {err}"
    );
    // The rejected release must not have moved/destroyed the clone.
    assert!(
        ca.path().exists(),
        "rejected misroute left the clone in place"
    );

    // Positive control: releasing into the owning pool succeeds.
    ca.release()
        .expect("release into the owning pool must succeed");
}

// ---------------------------------------------------------------------------
// 2. Push compare-and-swap state machine (exact outcomes)
// ---------------------------------------------------------------------------

#[test]
fn push_cas_exact_outcomes() {
    let h = Harness::setup(7);
    let repo = h.pool().repo(REPO_NAMES[0]);
    let anchor = h.anchor().clone();

    // Author three in-flight commits: X1 on anchor, X2 on X1, Y on anchor
    // (so Y diverges from the X-line).
    let c = repo.allocate(&h.work_dir.join("p0"), &anchor).unwrap();
    std::fs::write(c.path().join("x1"), "1\n").unwrap();
    add_and_commit(c.path(), "X1");
    let x1 = c.head().unwrap();
    std::fs::write(c.path().join("x2"), "2\n").unwrap();
    add_and_commit(c.path(), "X2");
    let x2 = c.head().unwrap();
    c.reset_to(&anchor).unwrap();
    std::fs::write(c.path().join("y"), "y\n").unwrap();
    add_and_commit(c.path(), "Y");
    let y = c.head().unwrap();
    repo.retain_commits(&c, "cas", &[x1.clone(), x2.clone(), y.clone()])
        .unwrap();

    // merge target starts at the anchor (Harness seeds it from main).
    let pf = repo.preflight_push_retained(&x1, MERGE_TARGET).unwrap();
    assert_eq!(pf.target_at.as_ref(), Some(&anchor));
    assert_eq!(pf.fast_forward_ok, Some(true));
    assert!(!pf.already_at_tip);

    // Pushed: FF X1 over anchor with a matching lease.
    assert_eq!(
        repo.push_retained_to_upstream(&x1, MERGE_TARGET, &anchor)
            .unwrap(),
        PushOutcome::Pushed {
            merged_sha: x1.clone(),
            previous_tip: anchor.clone(),
        }
    );

    // AlreadyAtTip: the tip is now X1; re-pushing X1 is a no-op.
    assert!(
        repo.preflight_push_retained(&x1, MERGE_TARGET)
            .unwrap()
            .already_at_tip
    );
    assert_eq!(
        repo.push_retained_to_upstream(&x1, MERGE_TARGET, &anchor)
            .unwrap(),
        PushOutcome::AlreadyAtTip { tip: x1.clone() }
    );

    // LeaseStale: push X2 with a stale expected (anchor) while tip is X1.
    assert_eq!(
        repo.push_retained_to_upstream(&x2, MERGE_TARGET, &anchor)
            .unwrap(),
        PushOutcome::LeaseStale {
            current_tip: x1.clone(),
            expected: anchor.clone(),
        }
    );

    // Pushed: X2 FF over X1 with the correct lease.
    assert_eq!(
        repo.push_retained_to_upstream(&x2, MERGE_TARGET, &x1)
            .unwrap(),
        PushOutcome::Pushed {
            merged_sha: x2.clone(),
            previous_tip: x1.clone(),
        }
    );

    // NotFastForward: Y does not descend from the current tip X2.
    // The harness upstream is unprotected (no `receive.denyNonFastForwards`),
    // so this asserts that `push_retained_to_upstream` enforces fast-forward
    // *itself* — refusing to force-rewind the branch to a non-descendant —
    // rather than relying on server-side protection.
    let pf3 = repo.preflight_push_retained(&y, MERGE_TARGET).unwrap();
    assert_eq!(pf3.target_at.as_ref(), Some(&x2));
    assert_eq!(pf3.fast_forward_ok, Some(false));
    assert_eq!(
        repo.push_retained_to_upstream(&y, MERGE_TARGET, &x2)
            .unwrap(),
        PushOutcome::NotFastForward {
            current_tip: x2.clone(),
        }
    );

    // TargetBranchMissing: a branch that does not exist upstream.
    let pf4 = repo.preflight_push_retained(&x1, "no-such-target").unwrap();
    assert_eq!(pf4.target_at, None);
    assert_eq!(pf4.fast_forward_ok, None);
    assert_eq!(
        repo.push_retained_to_upstream(&x1, "no-such-target", &anchor)
            .unwrap(),
        PushOutcome::TargetBranchMissing
    );

    // RemotePushOutcome (per-PR head ref on the fork):
    //   create -> idempotent re-push (same sha) -> lost-race (divergent sha).
    // Note `y` (not `x2`) is used for the lost-race case: `x2` fast-forwards
    // over `x1`, so a plain push would be accepted as `Pushed`. Only a
    // non-descendant (`y`) is rejected non-FF as `RefAlreadyExists`.
    assert_eq!(
        repo.push_retained_branch_to_remote(&x1, h.fork_str(), "pr-1")
            .unwrap(),
        RemotePushOutcome::Pushed { sha: x1.clone() }
    );
    assert_eq!(
        repo.push_retained_branch_to_remote(&x1, h.fork_str(), "pr-1")
            .unwrap(),
        RemotePushOutcome::AlreadyAtTarget { sha: x1.clone() }
    );
    assert_eq!(
        repo.push_retained_branch_to_remote(&y, h.fork_str(), "pr-1")
            .unwrap(),
        RemotePushOutcome::RefAlreadyExists {
            current_sha: x1.clone()
        }
    );

    c.release().unwrap();
}

// ---------------------------------------------------------------------------
// 3. Retain survives release + reallocation
// ---------------------------------------------------------------------------

#[test]
fn retain_survives_release_and_reallocation() {
    let h = Harness::setup(9);
    let repo = h.pool().repo(REPO_NAMES[0]);
    let anchor = h.anchor().clone();

    // Author an in-flight commit and retain it.
    let c = repo.allocate(&h.work_dir.join("r0"), &anchor).unwrap();
    std::fs::write(c.path().join("inflight"), "wip\n").unwrap();
    add_and_commit(c.path(), "in-flight work");
    let x = c.head().unwrap();
    repo.retain_commits(&c, "recover", std::slice::from_ref(&x))
        .unwrap();
    assert!(repo.retain_has_commit(&x).unwrap());

    // Release, then clean: X now lives ONLY among the mirror's retained
    // refs — not in any clone, not in a recycled slot, and never pushed
    // to the bare upstream. The mirror is also the pool's resolve
    // target, so X still resolves locally (a raw object in the store
    // resolves whether or not a ref points at it) even though the bare
    // upstream itself has never seen it.
    c.release().unwrap();
    repo.clean().unwrap();
    assert_eq!(repo.recycled_slot_count().unwrap(), 0);
    // A retaining ref — not a loose object that happens to linger — is what
    // keeps X: it is Held, and it survives a pruning GC of the mirror. This
    // test is the only user of the pool, so the GC runs quiescent.
    assert_eq!(repo.reachable(&x).unwrap(), clone_pool::Reachable::Held);
    git(
        &repo.root().join("pool.git"),
        &["gc", "--quiet", "--prune=now"],
    );
    assert_eq!(
        repo.resolve(&x).unwrap(),
        x,
        "X resolves locally via the mirror's retained refs"
    );

    // Allocate at X: the only possible source is the retain repo.
    let c2 = repo.allocate(&h.work_dir.join("r1"), &x).unwrap();
    assert_eq!(
        c2.head().unwrap(),
        x,
        "reallocated clone is at the retained commit"
    );
    assert!(c2.has_commit(&x).unwrap());
    assert!(c2.has_commit(&anchor).unwrap(), "still contains the anchor");
    assert!(c2.is_clean().unwrap());
    c2.release().unwrap();
}
