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
