//! A failed sweep is not proof a commit is absent.
//!
//! Resolving an abbreviated sha sweeps origin's branches and tags into the
//! mirror and matches the prefix locally. If that sweep *fails* — a network
//! drop, a full disk — nothing established that the commit does not exist,
//! so allocation must report a retryable error, not the terminal
//! `UnresolvableRef` that tells a caller to give up on a valid commit. A
//! `git` wrapper on `PATH` fails every `fetch`: for an abbreviated sha the
//! sweep is the only fetch `allocate` makes before resolving it.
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
fn allocate_reports_a_failed_sweep_as_retryable() {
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
    // A commit the mirror has not seen, named by abbreviation: only the
    // sweep can find it.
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
             for a in \"$@\"; do\n\
               if [ \"$a\" = fetch ]; then\n\
                 echo 'fatal: injected sweep failure' >&2; exit 128\n\
               fi\n\
             done\n\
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
        .allocate(&tmp.path().join("clone"), &unseen[..12])
        .expect_err("with the sweep failing, the commit cannot be reached");

    assert!(
        !matches!(err, CloneError::UnresolvableRef { .. }) && err.is_retryable(),
        "a failed sweep proves nothing absent: {err:?}"
    );
}
