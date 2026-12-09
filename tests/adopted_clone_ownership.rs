//! Whether a clone is in use is the caller's to say, not the pool's: a
//! clone outlives the process that allocated it whenever another adopts it.
//! So `allocate` never takes over a path an allocation record reserves, and
//! `reclaim_in` reclaims exactly the scope its caller vouches for.
//!
//! Each test allocates in a child copy of this binary that then exits, as
//! `clone-pool acquire` does, and adopts the clone afterwards.
#![cfg(unix)]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use clone_pool::{CloneError, RepoPool};
use common::{without_auto_maintenance, Harness, REPO_NAMES};

/// Set in a child run: which operation to perform.
const CHILD_OP: &str = "CP_ADOPT_CHILD_OP";
const CHILD_POOL: &str = "CP_ADOPT_CHILD_POOL";
const CHILD_DEST: &str = "CP_ADOPT_CHILD_DEST";
const CHILD_COMMIT: &str = "CP_ADOPT_CHILD_COMMIT";

/// The child side. Does nothing in an ordinary test run.
#[test]
fn child_entry() {
    let Ok(op) = std::env::var(CHILD_OP) else {
        return;
    };
    let pool = PathBuf::from(std::env::var(CHILD_POOL).unwrap());
    let dest = PathBuf::from(std::env::var(CHILD_DEST).unwrap());
    let commit = std::env::var(CHILD_COMMIT).unwrap();
    let repo = clone_pool::Pool::open(&pool).repo(REPO_NAMES[0]);
    let result = match op.as_str() {
        "allocate" => repo.allocate(&dest, &commit).map(drop),
        other => panic!("unknown child op {other}"),
    };
    // Exit here, so the harness runs nothing else in the child.
    match result {
        Ok(()) => std::process::exit(0),
        Err(e) => {
            eprintln!("child {op} failed: {e}");
            std::process::exit(3);
        }
    }
}

fn child(op: &str, pool: &Path, dest: &Path, commit: &str) -> Command {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    // The tests remove clones the child made, which background maintenance
    // it started could still be writing to.
    without_auto_maintenance(&mut cmd);
    cmd.args(["child_entry", "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD_OP, op)
        .env(CHILD_POOL, pool)
        .env(CHILD_DEST, dest)
        .env(CHILD_COMMIT, commit);
    cmd
}

/// Allocate `dest` at `commit` in a child process, which then exits.
/// Returns the child's pid.
fn allocate_in_exited_child(harness: &Harness, dest: &Path, commit: &str) -> u32 {
    let mut child = child("allocate", &harness.pool_dir, dest, commit)
        .spawn()
        .unwrap();
    let pid = child.id();
    let status = child.wait().unwrap();
    assert!(status.success(), "child allocate failed: {status}");
    pid
}

/// The allocation record for `dest`, as the bytes on disk, if there is one.
fn record_bytes(harness: &Harness, dest: &Path) -> Option<Vec<u8>> {
    let dir = harness.pool_dir.join(REPO_NAMES[0]).join("allocated");
    let needle = format!("\"dest_path\": \"{}\"", dest.display());
    let mut found: Vec<Vec<u8>> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "json"))
        .map(|path| std::fs::read(path).unwrap())
        .filter(|bytes| String::from_utf8_lossy(bytes).contains(&needle))
        .collect();
    assert!(
        found.len() <= 1,
        "more than one record for {}",
        dest.display()
    );
    found.pop()
}

/// Allocated by a process that has exited, adopted by this one, then its
/// directory removed without a release: the adopter's handle may still run
/// git there, so `allocate` refuses the path, naming the process that
/// allocated it, and leaves the record alone, until `discard` gives the path
/// up.
#[test]
fn allocate_refuses_a_removed_clones_path_whoever_allocated_it() {
    let harness = Harness::setup(1);
    let repo: RepoPool = harness.pool().repo(REPO_NAMES[0]);
    let dest = harness.work_dir.join("clone");
    let allocator = allocate_in_exited_child(&harness, &dest, harness.shas[1].as_str());

    let adopted = repo.adopt(&dest).unwrap();
    assert_eq!(adopted.head().unwrap(), harness.shas[1]);
    std::fs::remove_dir_all(&dest).unwrap();
    let record = record_bytes(&harness, &dest).expect("the record stays");

    match repo.allocate(&dest, harness.shas[2].as_str()) {
        Err(CloneError::DestinationAllocated { path, pid }) => {
            assert_eq!(path, dest);
            assert_eq!(pid, allocator, "names the process that allocated it");
        }
        other => panic!("expected DestinationAllocated, got {other:?}"),
    }
    assert!(!dest.exists(), "a refused allocation creates nothing");
    assert_eq!(record_bytes(&harness, &dest), Some(record));

    repo.discard(&dest).unwrap();
    let again = repo.allocate(&dest, harness.shas[2].as_str()).unwrap();
    assert_eq!(again.head().unwrap(), harness.shas[2]);
    again.release().unwrap();
}

/// The scope is the only test: reclaiming one session's directory takes its
/// clone, though no process holds it any more than the other session's,
/// and leaves alone a sibling whose name merely starts the same way, with
/// the work in it and its record.
#[test]
fn reclaim_in_takes_exactly_the_scope_it_is_given() {
    let harness = Harness::setup(1);
    let repo: RepoPool = harness.pool().repo(REPO_NAMES[0]);
    let done = harness.work_dir.join("session-1");
    let working = harness.work_dir.join("session-10");
    let done_dest = done.join("clone");
    let working_dest = working.join("clone");
    allocate_in_exited_child(&harness, &done_dest, harness.shas[1].as_str());
    allocate_in_exited_child(&harness, &working_dest, harness.shas[1].as_str());

    let adopted = repo.adopt(&working_dest).unwrap();
    std::fs::write(working_dest.join("work.txt"), "in progress\n").unwrap();
    let record = record_bytes(&harness, &working_dest).unwrap();

    assert_eq!(repo.reclaim_in(&done).unwrap(), 1);
    assert!(
        !done_dest.exists(),
        "the finished session's clone is reclaimed"
    );
    assert_eq!(record_bytes(&harness, &done_dest), None);
    assert_eq!(repo.recycled_slot_count().unwrap(), 1);

    assert_eq!(
        std::fs::read_to_string(working_dest.join("work.txt")).unwrap(),
        "in progress\n",
        "the other session's clone and its work stay"
    );
    assert_eq!(record_bytes(&harness, &working_dest), Some(record));
    assert_eq!(adopted.head().unwrap(), harness.shas[1]);
    std::fs::remove_file(working_dest.join("work.txt")).unwrap();
    adopted.release().unwrap();
}
