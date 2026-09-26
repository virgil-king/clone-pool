//! A probe that fails is not a probe that missed.
//!
//! Resolving an abbreviated sha sweeps origin's branches and tags into the
//! mirror, then matches the prefix locally with `rev-parse --verify`. If
//! that final probe *fails* — rather than answering "no match" — nothing
//! established that the commit is absent, so the error must be retryable,
//! not the terminal `UnresolvableRef`. A `git` wrapper on `PATH` fails every
//! `rev-parse --verify` with status 128 and lets everything else through.
//!
//! It lives in its own test binary because it changes `PATH` for the whole
//! process.

mod common;

use clone_pool::{CloneError, Pool};
use common::{git, git_commit};
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use tempfile::tempdir;

#[test]
fn a_failed_final_probe_is_retryable_not_unresolvable() {
    let tmp = tempdir().unwrap();
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    git_commit(&work, "c0");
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
    let unseen = git_commit(&work, "unseen");
    git(&work, &["push", "-q", bare.to_str().unwrap(), "main"]);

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
             if [ \"$1\" = rev-parse ] && [ \"$2\" = --verify ]; then\n\
               echo 'fatal: injected probe failure' >&2; exit 128\n\
             fi\n\
             exec \"{real}\" \"$@\"\n"
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    // SAFETY: this binary holds a single test, so no other thread reads the
    // environment concurrently.
    unsafe { std::env::set_var("PATH", format!("{}:{path}", bin.display())) };

    let err = repo
        .resolve(&unseen[..12])
        .expect_err("with every probe failing, nothing can be confirmed");

    assert!(
        !matches!(err, CloneError::UnresolvableRef { .. }) && err.is_retryable(),
        "a failed probe proves nothing absent: {err:?}"
    );
}
