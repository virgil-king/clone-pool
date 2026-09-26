//! `record_merged` must not turn a failed probe into a terminal verdict.
//!
//! When the merged sha is absent from the mirror, `record_merged` fetches it
//! and then probes for it. If that probe *fails* — as opposed to answering
//! "absent" — nothing has established that origin lacks the sha, so the
//! error must be retryable: a caller reconciling its merge records would
//! otherwise abandon a valid merge. A `git` wrapper on `PATH` lets the real
//! fetch succeed and then makes every later `cat-file` fail.
//!
//! It lives in its own test binary because it changes `PATH` for the whole
//! process.

mod common;

use clone_pool::{CloneError, Pool, Sha};
use common::{git, git_commit};
use std::os::unix::fs::PermissionsExt;
use std::process::Command;
use tempfile::tempdir;

#[test]
fn record_merged_reports_a_failed_post_fetch_probe_as_retryable() {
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

    // A merge result that exists only upstream.
    let merged = git_commit(&work, "merge result");
    git(&work, &["push", "-q", bare.to_str().unwrap(), "main"]);

    // The wrapper: after any fetch, every `cat-file` fails with status 128.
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
    let mark = tmp.path().join("fetched");
    let wrapper = bin.join("git");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\n\
             for a in \"$@\"; do\n\
               if [ \"$a\" = cat-file ] && [ -e \"{mark}\" ]; then\n\
                 echo 'fatal: injected probe failure' >&2; exit 128\n\
               fi\n\
               if [ \"$a\" = fetch ]; then touch \"{mark}\"; break; fi\n\
             done\n\
             exec \"{real}\" \"$@\"\n",
            mark = mark.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    // SAFETY: this binary holds a single test, so no other thread reads the
    // environment concurrently.
    unsafe { std::env::set_var("PATH", format!("{}:{path}", bin.display())) };

    let err = repo
        .record_merged(&Sha::new(merged.clone()))
        .expect_err("a failed probe must not be reported as success");

    assert!(
        mark.exists(),
        "the fetch must have run before the probe failed"
    );
    assert!(
        !matches!(err, CloneError::UnresolvableRef { .. }) && err.is_retryable(),
        "a failed probe proves nothing absent: {err:?}"
    );
    // Independently of the wrapper, the object really did land.
    let landed = Command::new(&real)
        .args(["cat-file", "-e", &merged])
        .current_dir(repo.source_path())
        .status()
        .unwrap();
    assert!(landed.success(), "the fetch landed the merged sha");
}
