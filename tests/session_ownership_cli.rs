//! End-to-end CLI coverage for `acquire --session` / `release --session` /
//! `sessions`, run against the built `clone-pool` binary.

mod common;

use std::path::Path;
use std::process::Command;

fn run_git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn init_source_repo(dir: &Path) -> String {
    run_git(dir, &["init", "-q"]);
    run_git(dir, &["config", "user.email", "t@t.com"]);
    run_git(dir, &["config", "user.name", "t"]);
    std::fs::write(dir.join("file.txt"), "hi\n").unwrap();
    run_git(dir, &["add", "."]);
    run_git(dir, &["commit", "-q", "-m", "init"]);
    String::from_utf8(
        Command::new("git")
            .args(["rev-parse", "HEAD"])
            .current_dir(dir)
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap()
    .trim()
    .to_string()
}

fn cli(state_dir: &Path, cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_clone-pool"))
        .args(args)
        .current_dir(cwd)
        .env("CLONE_POOL_STATE_DIR", state_dir)
        .output()
        .unwrap()
}

#[test]
fn absolute_dest_full_lifecycle_records_and_clears_ownership() {
    let tmp = tempfile::TempDir::new().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir(&src).unwrap();
    let sha = init_source_repo(&src);

    let pool = tmp.path().join("pool");
    let state = tmp.path().join("state");
    let dest = tmp.path().join("dest");

    let out = cli(
        &state,
        tmp.path(),
        &[
            "add",
            pool.to_str().unwrap(),
            "myrepo",
            src.to_str().unwrap(),
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = cli(
        &state,
        tmp.path(),
        &[
            "acquire",
            pool.to_str().unwrap(),
            "myrepo",
            dest.to_str().unwrap(),
            "--commit",
            &sha,
            "--session",
            "sess1",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = cli(&state, tmp.path(), &["sessions", "sess1", "--json"]);
    assert!(out.status.success());
    let json = String::from_utf8(out.stdout).unwrap();
    let records: serde_json::Value = serde_json::from_str(&json).unwrap();
    let arr = records.as_array().unwrap();
    assert_eq!(arr.len(), 1, "expected one outstanding record, got: {json}");
    assert_eq!(
        arr[0]["dest"],
        dest.canonicalize().unwrap().to_str().unwrap()
    );

    std::fs::write(dest.join("file.txt"), "hi\nmore\n").unwrap();
    run_git(&dest, &["commit", "-q", "-am", "wip"]);

    let out = cli(
        &state,
        tmp.path(),
        &[
            "release",
            dest.to_str().unwrap(),
            pool.to_str().unwrap(),
            "myrepo",
            "--session",
            "sess1",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = cli(&state, tmp.path(), &["sessions", "sess1", "--json"]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "[]");
}

#[test]
fn relative_dest_is_recorded_as_absolute_and_survives_read_from_different_cwd() {
    let tmp = tempfile::TempDir::new().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir(&src).unwrap();
    let sha = init_source_repo(&src);

    let pool = tmp.path().join("pool");
    let state = tmp.path().join("state");
    let work_a = tmp.path().join("work_a");
    std::fs::create_dir(&work_a).unwrap();
    let work_b = tmp.path().join("work_b");
    std::fs::create_dir(&work_b).unwrap();

    let out = cli(
        &state,
        tmp.path(),
        &[
            "add",
            pool.to_str().unwrap(),
            "myrepo",
            src.to_str().unwrap(),
        ],
    );
    assert!(out.status.success());

    // Acquire with a RELATIVE dest, run from work_a.
    let out = cli(
        &state,
        &work_a,
        &[
            "acquire",
            pool.to_str().unwrap(),
            "myrepo",
            "relative-dest",
            "--commit",
            &sha,
            "--session",
            "sess2",
        ],
    );
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // Query from a DIFFERENT cwd (work_b), where "relative-dest" doesn't resolve.
    let out = cli(&state, &work_b, &["sessions", "sess2", "--json"]);
    assert!(out.status.success());
    let json = String::from_utf8(out.stdout).unwrap();
    let records: serde_json::Value = serde_json::from_str(&json).unwrap();
    let arr = records.as_array().unwrap();
    assert_eq!(
        arr.len(),
        1,
        "relative-dest record must survive a query from a different cwd, got: {json}"
    );
    let stored_dest = arr[0]["dest"].as_str().unwrap();
    assert!(
        Path::new(stored_dest).is_absolute(),
        "stored dest must be absolute despite a relative CLI argument, got: {stored_dest}"
    );
}

/// A clone whose directory is deleted without a release leaves its
/// allocation record, which reserves the path: acquiring there again is
/// refused until `abandon` gives it up. The session's ownership record went
/// with the directory.
#[test]
fn abandon_frees_the_path_of_a_deleted_clone() {
    let tmp = tempfile::TempDir::new().unwrap();
    let src = tmp.path().join("src");
    std::fs::create_dir(&src).unwrap();
    let sha = init_source_repo(&src);
    let pool = tmp.path().join("pool");
    let state = tmp.path().join("state");
    let dest = tmp.path().join("dest");
    let ok = |out: std::process::Output| {
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    };
    // The test deletes the clone `acquire` made, which background
    // maintenance it started could still be writing to.
    let acquire = |session: &str| {
        common::without_auto_maintenance(&mut Command::new(env!("CARGO_BIN_EXE_clone-pool")))
            .args([
                "acquire",
                pool.to_str().unwrap(),
                "myrepo",
                dest.to_str().unwrap(),
                "--commit",
                &sha,
                "--session",
                session,
            ])
            .current_dir(tmp.path())
            .env("CLONE_POOL_STATE_DIR", &state)
            .output()
            .unwrap()
    };

    ok(cli(
        &state,
        tmp.path(),
        &[
            "add",
            pool.to_str().unwrap(),
            "myrepo",
            src.to_str().unwrap(),
        ],
    ));
    ok(acquire("sess3"));
    std::fs::remove_dir_all(&dest).unwrap();

    let out = acquire("sess3");
    assert!(
        !out.status.success(),
        "the deleted clone's path stays reserved"
    );
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("clone-pool abandon"),
        "points at a way out: {stderr}"
    );

    ok(cli(
        &state,
        tmp.path(),
        &[
            "abandon",
            dest.to_str().unwrap(),
            pool.to_str().unwrap(),
            "myrepo",
        ],
    ));
    let out = ok(cli(&state, tmp.path(), &["sessions", "sess3", "--json"]));
    assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "[]");

    ok(acquire("sess3"));
    assert!(dest.join(".git").exists());
}

#[test]
fn release_requires_the_current_owner_before_cleanup() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let state = root.join("state");
    let run = |args: &[&str]| cli(&state, root, args);
    std::fs::create_dir(root.join("src")).unwrap();
    let sha = init_source_repo(&root.join("src"));
    assert!(
        run(&["add", "pool", "repo", root.join("src").to_str().unwrap()])
            .status
            .success()
    );
    let acquire = |id| {
        run(&[
            "acquire",
            "pool",
            "repo",
            "work",
            "--commit",
            &sha,
            "--session",
            id,
        ])
    };
    let release = |id| run(&["release", "work", "pool", "repo", "--session", id]);
    let empty = |id| {
        let out = run(&["sessions", id, "--json"]);
        assert!(out.status.success());
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), "[]");
    };
    assert!(acquire("Alice").status.success());
    let marker = root.join("work/untracked");
    std::fs::write(&marker, "keep").unwrap();
    assert!(
        !release("Bob").status.success(),
        "Bob released Alice's clone"
    );
    assert!(!run(&["release", "work", "pool", "repo"]).status.success());
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "keep");
    let index = state.join("Alice.json");
    let snapshot = std::fs::read(&index).unwrap();
    assert!(release("Alice").status.success());
    std::fs::write(&index, &snapshot).unwrap();
    assert!(acquire("Carol").status.success());
    empty("Alice");
    assert!(!release("Alice").status.success());
    assert!(release("Carol").status.success());
    assert!(acquire("Alice").status.success());
    assert!(run(&["abandon", "work", "pool", "repo"]).status.success());
    assert!(acquire("Carol").status.success());
    empty("Alice");
    assert!(!release("Alice").status.success());
    assert!(release("Carol").status.success());
    assert!(!acquire("../bad").status.success());
    assert!(!root.join("work").exists());
    assert!(run(&["acquire", "pool", "repo", "work", "--commit", &sha])
        .status
        .success());
    assert!(!release("Alice").status.success());
    assert!(run(&["release", "work", "pool", "repo"]).status.success());
}

#[test]
fn stale_handle_and_index_cannot_follow_same_owner_to_new_allocation() {
    let h = common::Harness::setup(0);
    let repo = h.pool().repo("alpha");
    let state = h.work_dir.join("state");
    let dest = h.work_dir.join("work");
    let acquire = || {
        repo.allocate_for_session(&dest, h.anchor(), &state, "Alice")
            .unwrap()
    };
    let stale = acquire();
    let index = state.join("Alice.json");
    let snapshot = std::fs::read(&index).unwrap();
    repo.adopt(&dest)
        .unwrap()
        .release_for_session("Alice")
        .unwrap();
    let current = acquire();
    assert!(stale.release_for_session("Alice").is_err());
    assert!(repo.adopt(&dest).unwrap().release().is_err());
    let live = std::fs::read(&index).unwrap();
    std::fs::write(&index, snapshot).unwrap();
    assert!(clone_pool::list_ownership(&state, "Alice")
        .unwrap()
        .is_empty());
    std::fs::write(state.join("Bob.json"), live).unwrap();
    assert!(clone_pool::list_ownership(&state, "Bob")
        .unwrap()
        .is_empty());
    // An index can be lost. The pool still knows who can recover.
    current.release_for_session("Alice").unwrap();
}

#[test]
fn concurrent_pools_preserve_each_others_rows_and_replace_json_atomically() {
    use std::os::unix::fs::MetadataExt;
    let h = common::Harness::setup(0);
    let state = h.work_dir.join("state");
    let index = state.join("Alice.json");
    let lock = state.join("Alice.lock");
    let acquire = |name: &str, i| {
        h.pool()
            .repo(name)
            .allocate_for_session(
                &h.work_dir.join(format!("work-{i}")),
                h.anchor(),
                &state,
                "Alice",
            )
            .unwrap()
    };
    let first = acquire("alpha", 0);
    let old = std::fs::File::open(&index).unwrap();
    let inode = lock.metadata().unwrap().ino();
    first.release_for_session("Alice").unwrap();
    std::thread::scope(|threads| {
        for i in 1..=6 {
            let acquire = &acquire;
            threads.spawn(move || acquire(common::REPO_NAMES[i % 2], i));
        }
        clone_pool::list_ownership(&state, "Alice").unwrap();
    });
    assert_eq!(
        clone_pool::list_ownership(&state, "Alice").unwrap().len(),
        6
    );
    assert_eq!(inode, lock.metadata().unwrap().ino());
    assert_ne!(
        old.metadata().unwrap().ino(),
        index.metadata().unwrap().ino()
    );
    assert_eq!(
        serde_json::from_reader::<_, Vec<serde_json::Value>>(old)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn failed_index_write_and_legacy_ownership_require_safe_recovery() {
    let h = common::Harness::setup(0);
    let repo = h.pool().repo("alpha");
    let state = h.work_dir.join("state");
    let dest = h.work_dir.join("work");
    std::fs::create_dir(&state).unwrap();
    let index = state.join("Alice.json");
    std::fs::write(&index, "[").unwrap();
    let acquire = || repo.allocate_for_session(&dest, h.anchor(), &state, "Alice");
    assert!(acquire().is_err());
    assert!(!dest.exists());
    assert_eq!(std::fs::read_to_string(&index).unwrap(), "[");
    std::fs::write(&index, "[]").unwrap();
    acquire().unwrap();
    let path = repo
        .root()
        .join("allocated")
        .read_dir()
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut allocation: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    allocation["schema_version"] = 2.into();
    allocation.as_object_mut().unwrap().remove("owner");
    std::fs::write(path, allocation.to_string()).unwrap();
    let mut rows: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&index).unwrap()).unwrap();
    rows[0].as_object_mut().unwrap().remove("token");
    std::fs::write(index, rows.to_string()).unwrap();
    assert!(clone_pool::list_ownership(&state, "Alice")
        .unwrap()
        .is_empty());
    assert!(repo
        .adopt(&dest)
        .unwrap()
        .release_for_session("Alice")
        .is_err());
    assert!(repo.adopt(&dest).unwrap().release().is_err());
    repo.discard(&dest).unwrap();
    acquire().unwrap().release_for_session("Alice").unwrap();
}

#[test]
fn anonymous_scratch_cleanup_checks_identity_and_owner_before_reset() {
    let h = common::Harness::setup(0);
    let repo = h.pool().repo("alpha");
    let dest = h.work_dir.join("work");
    let stale = repo.allocate(&dest, h.anchor()).unwrap();
    stale.clone().release().unwrap();
    let current = repo.allocate(&dest, h.anchor()).unwrap();
    let marker = dest.join("keep");
    std::fs::write(&marker, "anonymous").unwrap();
    assert!(stale.clone().release_discarding_changes().is_err());
    assert!(stale.abandon().is_err());
    assert!(marker.exists());
    current.release_discarding_changes().unwrap();
    let owned = repo
        .allocate_for_session(&dest, h.anchor(), &h.work_dir, "Carol")
        .unwrap();
    std::fs::write(&marker, "owned").unwrap();
    assert!(repo.adopt_anonymous(&dest).is_err());
    assert!(repo.discard_anonymous(&dest).is_err());
    assert!(owned.clone().release_discarding_changes().is_err());
    assert!(owned.clone().abandon().is_err());
    assert!(marker.exists());
    owned.release_for_session("Carol").unwrap();
}

#[test]
fn missing_reservation_recovery_is_idempotent_and_never_deletes_a_clone() {
    let h = common::Harness::setup(0);
    let repo = h.pool().repo("alpha");
    let dest = h.work_dir.join("work");
    repo.clear_missing_anonymous(&dest).unwrap();
    repo.allocate(&dest, h.anchor()).unwrap();
    assert!(repo.clear_missing_anonymous(&dest).is_err());
    std::fs::rename(&dest, h.work_dir.join("saved")).unwrap();
    repo.clear_missing_anonymous(&dest).unwrap();
    let new = repo.allocate(&dest, h.anchor()).unwrap();
    new.clone().release().unwrap();
    new.abandon().unwrap();
}

#[test]
fn index_repair_cannot_transfer_or_hide_an_allocation() {
    use clone_pool::{clear_ownership, list_ownership, record_ownership};
    let h = common::Harness::setup(0);
    let repo = h.pool().repo("alpha");
    let dest = h.work_dir.join("work");
    let state = h.work_dir.join("state");
    let clone = repo
        .allocate_for_session(&dest, h.anchor(), &state, "Alice")
        .unwrap();
    let row = list_ownership(&state, "Alice").unwrap().pop().unwrap();
    std::fs::remove_file(state.join("Alice.json")).unwrap();
    assert!(record_ownership(&state, "Bob", row.clone()).is_err());
    record_ownership(&state, "Alice", row).unwrap();
    assert!(clear_ownership(&state, "Alice", &dest).is_err());
    assert_eq!(list_ownership(&state, "Alice").unwrap().len(), 1);
    clone.release_for_session("Alice").unwrap();
    clear_ownership(&state, "Alice", &dest).unwrap();
    assert!(list_ownership(&state, "Alice").unwrap().is_empty());
}
