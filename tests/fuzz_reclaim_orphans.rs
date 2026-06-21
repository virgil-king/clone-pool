//! Deterministic coverage for `RepoPool::reclaim_orphans_in` — the one
//! public API the in-process fuzz tests can only call as a no-op, because
//! every clone they allocate is owned by a *live* PID (the test process).
//!
//! To exercise the reclaim *effect* we need a genuinely dead owner. We
//! drive the `clone-pool` CLI binary to `acquire` a clone and exit: the
//! allocation record it leaves behind names the now-dead child PID, which
//! is exactly the orphan `reclaim_orphans_in` is designed to recover. This
//! also exercises the `acquire` CLI path end to end.
//!
//! (Tiny inherent caveat: the OS could in principle recycle the child's
//! PID onto a live process before we sweep, which would make the orphan
//! look alive. We sweep immediately after the child exits, so the window
//! is negligible.)

mod common;

use std::process::Command;

use common::{git, Harness, REPO_NAMES};

#[test]
fn reclaim_orphans_recovers_dead_pid_clone_and_respects_scope() {
    let harness = Harness::setup(1);
    let pool = harness.pool();
    let repo_name = REPO_NAMES[0];
    let repo = pool.repo(repo_name);
    let sha = harness.anchor().clone();

    // A clone acquired-and-abandoned by a child process.
    let dest = harness.work_dir.join("cli-acquired");
    let status = Command::new(env!("CARGO_BIN_EXE_clone-pool"))
        .args([
            "acquire",
            harness.pool_dir.to_str().unwrap(),
            repo_name,
            dest.to_str().unwrap(),
            "--commit",
            sha.as_str(),
        ])
        .status()
        .expect("spawn clone-pool acquire");
    assert!(status.success(), "CLI acquire should succeed");
    assert!(dest.exists(), "acquired clone exists at dest");
    assert_eq!(
        git(&dest, &["rev-parse", "HEAD"]),
        sha.as_str(),
        "acquired clone checked out at requested commit"
    );
    // The child fresh-cloned (no recycled slot existed), so the pool's
    // recycled count is still zero; the clone is a live (now orphaned)
    // allocation, not a recycled slot.
    assert_eq!(repo.recycled_slot_count().unwrap(), 0);

    // Scope is honored: a sweep that does not cover `dest` reclaims nothing.
    let out_of_scope = harness.work_dir.join("unrelated-subtree");
    std::fs::create_dir_all(&out_of_scope).unwrap();
    assert_eq!(
        repo.reclaim_orphans_in(&out_of_scope).unwrap(),
        0,
        "out-of-scope orphan must not be reclaimed"
    );
    assert!(dest.exists(), "out-of-scope sweep left the clone in place");

    // In scope: the dead-PID orphan is reclaimed into a recycled slot.
    assert_eq!(
        repo.reclaim_orphans_in(&harness.work_dir).unwrap(),
        1,
        "dead-PID orphan under scope is reclaimed"
    );
    assert!(!dest.exists(), "reclaimed clone moved out of its dest");
    assert_eq!(
        repo.recycled_slot_count().unwrap(),
        1,
        "reclaimed clone became a recycled slot"
    );

    // Idempotent: nothing left to reclaim.
    assert_eq!(repo.reclaim_orphans_in(&harness.work_dir).unwrap(), 0);
}

/// `reclaim_orphans_in` must *sanitize* a clone before recycling it — the
/// orphaned process may have died mid-edit, leaving a dirty worktree. The
/// recycled slot must come back clean (reset + `clean -fdx`) so the next
/// `allocate` gets a pristine clone.
#[test]
fn reclaim_sanitizes_a_dirty_orphan() {
    let harness = Harness::setup(2);
    let pool = harness.pool();
    let repo_name = REPO_NAMES[0];
    let repo = pool.repo(repo_name);
    let sha = harness.anchor().clone();

    let dest = harness.work_dir.join("dirty-orphan");
    let status = Command::new(env!("CARGO_BIN_EXE_clone-pool"))
        .args([
            "acquire",
            harness.pool_dir.to_str().unwrap(),
            repo_name,
            dest.to_str().unwrap(),
            "--commit",
            sha.as_str(),
        ])
        .status()
        .expect("spawn clone-pool acquire");
    assert!(status.success());

    // Simulate a crash mid-edit: modify a tracked file and drop untracked junk.
    std::fs::write(dest.join("README.md"), "half-written change\n").unwrap();
    std::fs::write(dest.join("untracked-junk"), "junk\n").unwrap();
    assert!(
        !git(&dest, &["status", "--porcelain"]).is_empty(),
        "orphan worktree is dirty before reclaim"
    );

    // Reclaim the dead-PID, dirty orphan.
    assert_eq!(repo.reclaim_orphans_in(&harness.work_dir).unwrap(), 1);
    assert!(!dest.exists());
    assert_eq!(repo.recycled_slot_count().unwrap(), 1);

    // The reclaimed clone was sanitized *before* recycling: inspect the
    // recycled slot directly (not via allocate, which would clean it anyway).
    let clones_dir = repo.root().join("clones");
    let slot = std::fs::read_dir(&clones_dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .expect("exactly one recycled slot");
    assert!(
        git(&slot, &["status", "--porcelain"]).is_empty(),
        "reclaimed slot must be clean"
    );
    assert!(
        !slot.join("untracked-junk").exists(),
        "reclaim must have removed untracked junk"
    );
}
