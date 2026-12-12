#![cfg(feature = "cli")]

//! Git settings exported by a caller (for example a hook) must not
//! redirect operations into the caller's checkout.

mod common;

use clone_pool::Pool;
use common::{add_and_commit, git};
use std::{fs, path::Path, process::Command};
use tempfile::tempdir;

fn init(dir: &Path) -> String {
    fs::create_dir(dir).unwrap();
    git(dir, &["init", "-q", "-b", "main"]);
    fs::write(dir.join("tracked"), "base").unwrap();
    add_and_commit(dir, "base")
}

#[test]
fn discard_only_cleans_the_allocation() {
    check_discard(|cmd, other| {
        cmd.env("GIT_DIR", other.join(".git"))
            .env("GIT_WORK_TREE", other);
    });
}

#[test]
fn discard_ignores_an_inherited_index() {
    check_discard(|cmd, other| {
        cmd.env("GIT_INDEX_FILE", other.join(".git/index"));
    });
}

fn check_discard(set_env: impl FnOnce(&mut Command, &Path)) {
    let tmp = tempdir().unwrap();
    let source = tmp.path().join("source");
    let sha = init(&source);
    let pool = tmp.path().join("pool");
    let repo = Pool::open(&pool).repo("r");
    repo.init(source.to_str().unwrap(), Some("main")).unwrap();
    let dest = tmp.path().join("dest");
    let clone = repo.allocate(&dest, &sha).unwrap();
    let other = tmp.path().join("other");
    init(&other);

    for dir in [&dest, &other] {
        fs::write(dir.join("tracked"), "staged").unwrap();
        git(dir, &["add", "tracked"]);
        fs::write(dir.join("tracked"), "unstaged").unwrap();
        fs::write(dir.join("untracked"), "keep").unwrap();
    }
    let index = fs::read(other.join(".git/index")).unwrap();
    let refs = git(&other, &["show-ref", "--head"]);

    let mut cmd = Command::new(env!("CARGO_BIN_EXE_clone-pool"));
    set_env(&mut cmd, &other);
    let out = cmd
        .arg("discard")
        .arg(&dest)
        .arg(&pool)
        .arg("r")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(other.join("tracked")).unwrap(),
        "unstaged"
    );
    assert_eq!(fs::read_to_string(other.join("untracked")).unwrap(), "keep");
    assert_eq!(fs::read(other.join(".git/index")).unwrap(), index);
    assert_eq!(git(&other, &["show-ref", "--head"]), refs);
    assert!(clone.is_clean().unwrap());
    assert_eq!(fs::read_to_string(dest.join("tracked")).unwrap(), "base");
}

#[test]
fn ensure_fetches_and_records_the_branch_in_the_mirror() {
    let tmp = tempdir().unwrap();
    let source = tmp.path().join("source");
    init(&source);
    let pool = tmp.path().join("pool");
    let repo = Pool::open(&pool).repo("r");
    repo.init(source.to_str().unwrap(), Some("main")).unwrap();

    git(&source, &["checkout", "-b", "topic"]);
    fs::write(source.join("tracked"), "new content").unwrap();
    let tip = add_and_commit(&source, "topic");
    // The caller can see the new commit. The mirror must still fetch
    // it into its own store and be able to update refs outside the hook.
    let out = Command::new(env!("CARGO_BIN_EXE_clone-pool"))
        .arg("ensure")
        .arg(&pool)
        .args(["r", "--branch", "topic"])
        .env("GIT_OBJECT_DIRECTORY", source.join(".git/objects"))
        .env(
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
            source.join(".git/objects"),
        )
        .env("GIT_QUARANTINE_PATH", source.join(".git/objects"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    fs::rename(&source, tmp.path().join("offline")).unwrap();
    assert_eq!(repo.resolve("topic").unwrap().as_str(), tip);
}
