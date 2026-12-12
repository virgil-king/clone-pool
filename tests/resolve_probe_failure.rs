//! A probe that fails is not a probe that missed.
//!
//! Resolving an abbreviated sha sweeps origin's branches and tags into the
//! mirror, then matches the prefix locally with `rev-parse --verify`. If
//! that final probe *fails* — rather than answering "no match" — nothing
//! established that the commit is absent, so the error must be retryable,
//! not the terminal `UnresolvableRef`. A Git wrapper records lookups and
//! fetches, then injects failures into the speculative and final probes.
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
    let base = git_commit(&work, "c0");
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
            r#"#!/bin/sh
dir=$(dirname "$0")
case "$1" in
  ls-remote|fetch) echo "$*" >> "$dir/access" ;;
esac
if [ -f "$dir/speculative" ] && [ "$2" = "--disambiguate={base}" ]; then
  exit 128
fi
if [ -f "$dir/fail" ] && [ "$1" = rev-parse ] && [ "$2" = --verify ]; then
  echo 'fatal: injected probe failure' >&2
  exit 128
fi
exec "{real}" "$@"
"#
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    // SAFETY: this binary holds a single test, so no other thread reads the
    // environment concurrently.
    unsafe { std::env::set_var("PATH", format!("{}:{path}", bin.display())) };

    // Keep both clones live after each pair so the next pair starts fresh.
    let access = bin.join("access");
    for (index, pool) in [
        repo.clone(),
        repo.clone().with_upstream(bare.to_str().unwrap()),
    ]
    .into_iter()
    .enumerate()
    {
        let dest = tmp.path().join(format!("slot-{index}"));
        std::fs::write(&access, "").unwrap();
        let first = pool.allocate(&dest, &base).unwrap();
        assert_eq!(first.head().unwrap().as_str(), base);
        first.release().unwrap();
        let second = pool.allocate(&dest, &base).unwrap();
        assert_eq!(second.head().unwrap().as_str(), base);
        second.reuse_at(&base).unwrap();
        assert_eq!(std::fs::read_to_string(&access).unwrap(), "");
        second.release().unwrap();

        for name in ["recycled", "fresh"] {
            std::fs::write(&access, "").unwrap();
            let path = tmp.path().join(format!("{name}-{index}"));
            let clone = pool.allocate(&path, &base[..12]).unwrap();
            assert_eq!(clone.head().unwrap().as_str(), base);
            let log = std::fs::read_to_string(&access).unwrap();
            assert_eq!(log.lines().count(), 1, "{log}");
            assert!(log.starts_with("ls-remote "), "{log}");
        }
    }

    let dest = tmp.path().join("probe");
    // A speculative failure can still resolve via the ordinary origin path.
    std::fs::write(bin.join("speculative"), "").unwrap();
    for _ in 0..2 {
        std::fs::write(&access, "").unwrap();
        let clone = repo.allocate(&dest, &base).unwrap();
        assert_eq!(clone.head().unwrap().as_str(), base);
        assert!(std::fs::read_to_string(&access)
            .unwrap()
            .starts_with("ls-remote "));
        clone.release().unwrap();
    }

    let seed = repo.allocate(&tmp.path().join("seed"), &base).unwrap();
    std::fs::write(bin.join("fail"), "").unwrap();
    let check_failure = |slots| {
        let err = repo.allocate(&dest, &unseen[..12]).unwrap_err();
        assert!(
            !matches!(err, CloneError::UnresolvableRef { .. }) && err.is_retryable(),
            "{err:?}"
        );
        assert_eq!(repo.recycled_slot_count().unwrap(), slots);
    };
    check_failure(0);
    seed.release().unwrap();
    check_failure(1);

    let err = repo
        .resolve(&unseen[..12])
        .expect_err("with every probe failing, nothing can be confirmed");

    assert!(
        !matches!(err, CloneError::UnresolvableRef { .. }) && err.is_retryable(),
        "a failed probe proves nothing absent: {err:?}"
    );
}
