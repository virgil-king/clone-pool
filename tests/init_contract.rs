//! `RepoPool::init`'s contract with its caller: which branch it builds the
//! mirror for, and what it does with a pool directory it cannot read.

mod common;

use clone_pool::Pool;
use common::{git, git_commit};
use std::path::{Path, PathBuf};
use tempfile::tempdir;

/// A bare upstream whose default branch is `default_branch`, with one commit
/// on it. Returns the bare repo's path and that commit's sha.
fn upstream(root: &Path, default_branch: &str) -> (PathBuf, String) {
    let work = root.join("upstream-work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", default_branch]);
    let sha = git_commit(&work, "initial");
    let bare = root.join("upstream.git");
    git(
        root,
        &[
            "clone",
            "-q",
            "--bare",
            work.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    (bare, sha)
}

/// A pool directory holding clone-pool's legacy two-repo layout (a
/// `template/` checkout and a `retained.git/` retain repo) is one this
/// version does not read. `init` refuses it and builds nothing, rather than
/// building a mirror beside the legacy directories: that would silently
/// strand whatever the legacy retain repo held, and the legacy `tip-*`
/// worktrees would then shadow the mirror's own.
#[test]
fn init_refuses_a_pool_in_the_legacy_layout() {
    for marker in ["template", "retained.git"] {
        let tmp = tempdir().unwrap();
        let (bare, _) = upstream(tmp.path(), "main");
        let repo_dir = tmp.path().join("pool").join("r");
        std::fs::create_dir_all(repo_dir.join(marker)).unwrap();
        let repo = Pool::open(tmp.path().join("pool")).repo("r");

        let err = repo
            .init(bare.to_str().unwrap(), "main")
            .expect_err("init must refuse a legacy-layout pool");

        let msg = err.to_string();
        assert!(
            msg.contains(marker),
            "the error names what it found ({marker}): {msg}"
        );
        assert!(
            !repo_dir.join("pool.git").exists(),
            "a refused init builds no mirror beside the legacy {marker}"
        );
    }
}
