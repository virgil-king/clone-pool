//! The sweep verifies exactly the histories it fetched.
//!
//! Resolving an abbreviated sha sweeps origin's branch and tag tips into the
//! mirror, walking each fetched history before any of it lands. If the sweep
//! fetched *by ref name* but walked the tips an earlier listing reported, a
//! ref moving in between would land a history nobody walked. Here origin's
//! `topic` moves, between the listing and the fetch, to a commit whose
//! history origin holds only shallowly — so what lands must be exactly what
//! was walked, and that history must not reach the mirror.
//!
//! A `git` wrapper on `PATH` moves the ref right after the sweep's listing.
//! It lives in its own test binary because it changes `PATH` for the whole
//! process.

use clone_pool::{Pool, Sha};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use tempfile::tempdir;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn a_ref_moving_during_a_sweep_lands_nothing_unwalked() {
    let tmp = tempdir().unwrap();
    // History A—B—C—D on `topic`.
    let work = tmp.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "topic"]);
    let mut shas = Vec::new();
    for name in ["A", "B", "C", "D"] {
        git(&work, &["commit", "-q", "--allow-empty", "-m", name]);
        shas.push(git(&work, &["rev-parse", "HEAD"]));
    }
    let (a, d) = (shas[0].clone(), shas[3].clone());
    // Origin holds D and C (C shallow, B absent), plus A; `main` and
    // `topic` both at A to begin with.
    let origin = tmp.path().join("origin.git");
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            "--bare",
            "--depth",
            "2",
            "--branch",
            "topic",
            &format!("file://{}", work.display()),
            origin.to_str().unwrap(),
        ],
    );
    git(
        &origin,
        &[
            "fetch",
            "-q",
            work.to_str().unwrap(),
            &format!("{a}:refs/heads/main"),
        ],
    );
    git(&origin, &["update-ref", "refs/heads/topic", &a]);

    let repo = Pool::open(tmp.path().join("pool")).repo("r");
    repo.init(origin.to_str().unwrap(), Some("main")).unwrap();

    // After the sweep's listing (`ls-remote --refs --heads --tags`) runs,
    // move origin's `topic` to D before handing the listing back.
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
             case \" $* \" in\n\
               *\" ls-remote \"*\" --heads \"*)\n\
                 out=$(\"{real}\" \"$@\"); rc=$?\n\
                 \"{real}\" -C \"{origin}\" update-ref refs/heads/topic {d}\n\
                 printf '%s\\n' \"$out\"; exit $rc;;\n\
             esac\n\
             exec \"{real}\" \"$@\"\n",
            origin = origin.display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = std::env::var("PATH").unwrap();
    // SAFETY: this binary holds a single test, so no other thread reads the
    // environment concurrently.
    unsafe { std::env::set_var("PATH", format!("{}:{path}", bin.display())) };

    let _ = repo.resolve(&d[..12]);

    let landed = Command::new(&real)
        .args(["cat-file", "-e", &d])
        .current_dir(repo.source_path())
        .status()
        .unwrap()
        .success();
    assert!(!landed, "D's incomplete history must not reach the mirror");
    assert!(
        !repo.retain_borrowed("job", &Sha::new(d)).unwrap_or(false),
        "nothing incomplete may be borrowed"
    );
}
