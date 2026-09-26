//! `RepoPool::resolve` must not hand its answer through `FETCH_HEAD`.
//!
//! `FETCH_HEAD` is one file per repository, overwritten by every fetch into
//! it, so a resolver that fetches and then reads `FETCH_HEAD` back can return
//! whatever another caller's concurrent fetch left there. This test makes
//! that interleaving deterministic: a `git` wrapper on `PATH` runs the real
//! git, and after any fetch into the mirror writes another branch's commit
//! into its `FETCH_HEAD` — exactly what a concurrent `resolve` of that other
//! branch would leave behind.
//!
//! It lives in its own test binary because it changes `PATH` for the whole
//! process.

mod common;

use clone_pool::Pool;
use common::{git, git_commit};
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use tempfile::tempdir;

#[test]
fn resolve_returns_the_named_branchs_commit_even_when_fetch_head_is_overwritten() {
    let tmp = tempdir().unwrap();

    // Upstream with `main` plus two branches at distinct commits.
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    git_commit(&work, "c0");
    git(&work, &["checkout", "-q", "-b", "race-a"]);
    let sha_a = git_commit(&work, "a");
    git(&work, &["checkout", "-q", "-b", "race-b", "main"]);
    let sha_b = git_commit(&work, "b");
    git(&work, &["checkout", "-q", "main"]);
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

    // A mirror built for `main` only: neither race branch is local.
    let repo = Pool::open(tmp.path().join("pool")).repo("r");
    repo.init(bare.to_str().unwrap(), Some("main")).unwrap();
    // The concurrent caller whose fetch lands in FETCH_HEAD has `race-b`'s
    // commit in the mirror, as its own resolve of `race-b` would.
    assert_eq!(repo.resolve("race-b").unwrap().as_str(), sha_b);

    // The wrapper: real git, then clobber FETCH_HEAD after any fetch.
    let real = String::from_utf8(
        Command::new("sh")
            .args(["-c", "command -v git"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string();
    let bin = tmp.path().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let wrapper = bin.join("git");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\n\
             \"{real}\" \"$@\"; rc=$?\n\
             for a in \"$@\"; do\n\
               if [ \"$a\" = fetch ]; then\n\
                 d=$(\"{real}\" rev-parse --git-dir 2>/dev/null) && \\\n\
                   printf '%s\\t\\tbranch race-b\\n' \"{sha_b}\" > \"$d/FETCH_HEAD\"\n\
                 break\n\
               fi\n\
             done\n\
             exit $rc\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    // SAFETY: this binary holds a single test, so no other thread reads the
    // environment concurrently.
    unsafe { std::env::set_var("PATH", format!("{}:{path}", bin.display())) };

    let got = repo.resolve("race-a").unwrap();

    assert_eq!(
        got.as_str(),
        sha_a,
        "resolve(race-a) must return race-a's commit, not whatever FETCH_HEAD holds"
    );
}
