//! Turning on git's tracing must not break the pool.
//!
//! clone-pool's ref probes treat anything git writes to stderr as a sign it
//! could not read every ref. `GIT_TRACE` and its relatives write trace
//! output to stderr, so with tracing on — an operator debugging something
//! else — a clean miss or an ordinary drop or release must still succeed.
//!
//! It lives in its own test binary because it sets environment variables
//! for the whole process.

mod common;

use clone_pool::{Pool, Reachable, Sha};
use common::{git, git_commit};
use tempfile::tempdir;

#[test]
fn routine_operations_succeed_with_git_tracing_on() {
    let tmp = tempdir().unwrap();
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    let base = Sha::new(git_commit(&work, "c0"));
    let bare = tmp.path().join("upstream.git");
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            "--bare",
            work.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    let repo = Pool::open(tmp.path().join("pool")).repo("r");
    repo.init(bare.to_str().unwrap(), Some("main")).unwrap();
    repo.retain_borrowed("ns", &base).unwrap();
    let clone = repo
        .allocate(&tmp.path().join("clone"), base.as_str())
        .unwrap();

    // SAFETY: this binary holds a single test, so no other thread reads the
    // environment concurrently.
    unsafe {
        std::env::set_var("GIT_TRACE", "1");
        std::env::set_var("GIT_TRACE2", "1");
        std::env::set_var("GIT_TRACE_PERFORMANCE", "1");
    }
    // Tracing can also be switched on in git's config rather than the
    // environment.
    let global = tmp.path().join("trace.gitconfig");
    std::fs::write(&global, "[trace2]\n\tnormalTarget = 2\n").unwrap();
    // SAFETY: as above.
    unsafe { std::env::set_var("GIT_CONFIG_GLOBAL", &global) };

    let unknown = Sha::new("0000000000000000000000000000000000000001");
    assert_eq!(repo.reachable(&unknown).unwrap(), Reachable::NotHeld);
    assert_eq!(repo.reachable(&base).unwrap(), Reachable::Held);
    repo.drop_retained("ns").unwrap();
    clone.release().unwrap();
}
