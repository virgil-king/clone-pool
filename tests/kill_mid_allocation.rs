//! A process killed part way through an allocation or a `reuse_at` must
//! leave a clone that `RepoPool::adopt` refuses.
//!
//! A `git` wrapper on `PATH` counts the git commands this test binary runs
//! and, after the `n`th, kills the process that ran it. Each test runs the
//! operation in a child copy of this binary once for every `n` until the
//! operation completes without being killed, and after each kill checks what
//! adopting the clone gives.
//!
//! Linux only: the wrapper tells this binary's git commands from git's own
//! subprocesses through `/proc/<ppid>/exe`.
#![cfg(target_os = "linux")]

mod common;

use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use clone_pool::{CloneError, RepoPool, Sha};
use common::{add_and_commit, git, Harness, REPO_NAMES};

/// Set in a child run: which operation to perform.
const CHILD_OP: &str = "CP_KILL_CHILD_OP";
const CHILD_POOL: &str = "CP_KILL_CHILD_POOL";
const CHILD_DEST: &str = "CP_KILL_CHILD_DEST";
const CHILD_COMMIT: &str = "CP_KILL_CHILD_COMMIT";

/// A child run never gets past this many kill points; a bound on the loop.
const MAX_GIT_COMMANDS: usize = 200;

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
        "reuse_at" => repo.adopt(&dest).and_then(|clone| clone.reuse_at(&commit)),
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

/// A directory holding a `git` that kills its caller after the `n`th git
/// command this test binary runs, `n` read from `$CP_KILL_AT`.
struct KillingGit {
    dir: tempfile::TempDir,
}

impl KillingGit {
    fn new() -> Self {
        let real = String::from_utf8(
            Command::new("sh")
                .args(["-c", "command -v git"])
                .output()
                .unwrap()
                .stdout,
        )
        .unwrap();
        let real = real.trim();
        assert!(!real.is_empty(), "no git on PATH");
        let dir = tempfile::tempdir().unwrap();
        let script = format!(
            r#"#!/bin/sh
if [ "$(readlink /proc/$PPID/exe)" = "$CP_KILL_EXE" ]; then
    n=$(( $(cat "$CP_KILL_COUNTER" 2>/dev/null || echo 0) + 1 ))
    echo "$n" > "$CP_KILL_COUNTER"
    echo "$n: git $*" >> "$CP_KILL_COUNTER.log"
    if [ "$n" = "$CP_KILL_AT" ]; then
        "{real}" "$@"
        status=$?
        kill -9 "$PPID"
        exit $status
    fi
fi
exec "{real}" "$@"
"#
        );
        let path = dir.path().join("git");
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        KillingGit { dir }
    }

    /// Run `op` in a child, killed after its `kill_at`th git command (never,
    /// for 0). Returns whether it was killed.
    fn run(&self, op: &str, pool: &Path, dest: &Path, commit: &str, kill_at: usize) -> bool {
        let exe = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
        let counter = self.dir.path().join(format!("count-{op}-{kill_at}"));
        let path = format!(
            "{}:{}",
            self.dir.path().display(),
            std::env::var("PATH").unwrap()
        );
        let out = Command::new(&exe)
            .args(["child_entry", "--exact", "--nocapture", "--test-threads=1"])
            .env("PATH", path)
            .env("CP_KILL_EXE", &exe)
            .env("CP_KILL_COUNTER", &counter)
            .env("CP_KILL_AT", kill_at.to_string())
            .env(CHILD_OP, op)
            .env(CHILD_POOL, pool)
            .env(CHILD_DEST, dest)
            .env(CHILD_COMMIT, commit)
            .output()
            .unwrap();
        if out.status.signal() == Some(libc::SIGKILL) {
            return true;
        }
        assert!(
            out.status.success(),
            "child {op} (kill_at {kill_at}) failed: {}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        let log = std::fs::read_to_string(counter.with_extension("log")).unwrap_or_default();
        assert!(
            kill_at == 0 || !log.lines().any(|l| l.starts_with(&format!("{kill_at}:"))),
            "child ran git command {kill_at} but was not killed:\n{log}"
        );
        false
    }
}

fn is_unfinished(result: &Result<clone_pool::AllocatedClone, CloneError>) -> bool {
    matches!(result, Err(CloneError::UnfinishedAllocation { .. }))
}

/// Kill an allocation after each of its git commands in turn. Every kill
/// leaves a clone that `adopt` refuses, and `reclaim_orphans_in` removes it.
fn kill_at_every_step_of_allocate(recycled: bool) {
    let harness = Harness::setup(1);
    let repo: RepoPool = harness.pool().repo(REPO_NAMES[0]);
    let killer = KillingGit::new();
    // Not the mirror's `HEAD`: a fresh `git clone` lands on `HEAD`, so a
    // clone killed after it holds this commit but is not at it.
    let wanted = harness.shas[1].clone();
    assert_ne!(wanted, *harness.anchor());

    let mut unfinished = 0;
    for kill_at in 1..=MAX_GIT_COMMANDS {
        repo.clean().unwrap();
        if recycled {
            let seed = harness.work_dir.join(format!("seed-{kill_at}"));
            repo.allocate(&seed, harness.anchor())
                .unwrap()
                .release()
                .unwrap();
            assert_eq!(repo.recycled_slot_count().unwrap(), 1);
        }
        let dest = harness.work_dir.join(format!("alloc-{kill_at}"));

        if !killer.run(
            "allocate",
            &harness.pool_dir,
            &dest,
            wanted.as_str(),
            kill_at,
        ) {
            // Ran to the end: the allocation finished.
            let clone = repo
                .adopt(&dest)
                .expect("a finished allocation is adoptable");
            assert_eq!(clone.head().unwrap(), wanted);
            assert!(kill_at > 1, "the child ran no git command");
            eprintln!(
                "allocate(recycled={recycled}): {} kill points, {unfinished} unfinished",
                kill_at - 1
            );
            assert!(unfinished > 0, "no kill left an unfinished clone");
            return;
        }

        // Whatever a kill leaves at the destination, `adopt` reports it as
        // unfinished, so a caller knows to discard it and allocate again.
        match repo.adopt(&dest) {
            Ok(clone) => panic!(
                "kill after git command {kill_at}: adopted a clone at {} \
                 (wanted {wanted})",
                clone.head().map(|h| h.to_string()).unwrap_or_default()
            ),
            Err(CloneError::UnfinishedAllocation { .. }) => unfinished += 1,
            // Killed before the destination was made: there is nothing to adopt.
            Err(_) if !dest.exists() => {}
            Err(e) => panic!(
                "kill after git command {kill_at}: left {} that adopt does not \
                 report as unfinished: {e}",
                dest.display()
            ),
        }

        // The child is dead, so reclaim scraps whatever it left.
        repo.reclaim_orphans_in(&dest).unwrap();
        assert!(
            !dest.exists(),
            "kill after git command {kill_at}: reclaim left {}",
            dest.display()
        );
        assert!(
            !is_unfinished(&repo.adopt(&dest)),
            "kill after git command {kill_at}: reclaim left the record"
        );
        if !recycled {
            assert_eq!(
                repo.recycled_slot_count().unwrap(),
                0,
                "kill after git command {kill_at}: reclaim recycled an unfinished clone"
            );
        }
    }
    panic!("allocate ran more than {MAX_GIT_COMMANDS} git commands");
}

#[test]
fn kill_during_fresh_allocation_is_never_adopted() {
    kill_at_every_step_of_allocate(false);
}

#[test]
fn kill_during_recycled_allocation_is_never_adopted() {
    kill_at_every_step_of_allocate(true);
}

/// Kill a `reuse_at` from `start` to `wanted` after each of its git commands
/// in turn. A clone it left is adoptable only while it is still at the
/// commit it was at; once `HEAD` may have moved, `adopt` refuses it.
/// Removing the clone and allocating the path again gives a clone at the
/// commit asked for. A child makes each clone, so, as for a process that
/// allocated a clone and was killed in its `reuse_at`, the record's owner
/// is dead: a live owner's record would still reserve the path. `wanted` gives the target for each run, called after
/// the clone is allocated; `fetches` says the clone lacks it.
fn kill_at_every_step_of_reuse_at(
    harness: &Harness,
    repo: &RepoPool,
    start: &Sha,
    mut wanted: impl FnMut() -> Sha,
    fetches: bool,
) {
    let killer = KillingGit::new();
    let mut refused_from = None;
    for kill_at in 1..=MAX_GIT_COMMANDS {
        let dest = harness.work_dir.join(format!("reuse-{fetches}-{kill_at}"));
        assert!(!killer.run("allocate", &harness.pool_dir, &dest, start.as_str(), 0));
        let clone = repo.adopt(&dest).unwrap();
        let wanted = &wanted();
        assert_eq!(clone.has_commit(wanted.as_str()).unwrap(), !fetches);

        if !killer.run(
            "reuse_at",
            &harness.pool_dir,
            &dest,
            wanted.as_str(),
            kill_at,
        ) {
            let clone = repo.adopt(&dest).expect("a finished reuse_at is adoptable");
            assert_eq!(clone.head().unwrap(), *wanted);
            let refused_from = refused_from.expect("no kill left an unfinished clone");
            assert!(
                refused_from > 1,
                "reuse_at moved nothing before its first git command"
            );
            eprintln!(
                "reuse_at (fetches={fetches}): {} kill points, refused from {refused_from}",
                kill_at - 1
            );
            return;
        }

        match repo.adopt(&dest) {
            Ok(clone) => {
                assert!(
                    refused_from.is_none(),
                    "kill after git command {kill_at}: adopted, though a kill after \
                     command {} was refused",
                    refused_from.unwrap()
                );
                assert_eq!(
                    clone.head().unwrap(),
                    *start,
                    "kill after git command {kill_at}: adopted a clone that moved"
                );
                clone.release().unwrap();
            }
            Err(CloneError::UnfinishedAllocation { path }) => {
                assert_eq!(path, dest);
                refused_from.get_or_insert(kill_at);
                // What a caller does with a refused clone: remove it and
                // allocate the path afresh, which replaces the record.
                std::fs::remove_dir_all(&dest).unwrap();
                let again = repo.allocate(&dest, wanted).unwrap();
                assert_eq!(again.head().unwrap(), *wanted);
                let adopted = repo.adopt(&dest).expect("the new allocation is adoptable");
                assert_eq!(git(adopted.path(), &["rev-parse", "HEAD"]), wanted.as_str());
                adopted.release().unwrap();
            }
            Err(e) => panic!("kill after git command {kill_at}: unexpected error {e}"),
        }
    }
    panic!("reuse_at ran more than {MAX_GIT_COMMANDS} git commands");
}

#[test]
fn kill_during_reuse_at_is_never_adopted() {
    let harness = Harness::setup(1);
    let repo = harness.pool().repo(REPO_NAMES[0]);
    let wanted = harness.shas[2].clone();
    kill_at_every_step_of_reuse_at(&harness, &repo, &harness.shas[1], || wanted.clone(), false);
}

/// The same, to a commit retained in the mirror after the clone was made,
/// so `reuse_at` runs its fetches first. (A clone made earlier shares the
/// mirror's whole object store, so the commit must be newer than it.)
#[test]
fn kill_during_reuse_at_that_fetches_is_never_adopted() {
    let harness = Harness::setup(1);
    let repo = harness.pool().repo(REPO_NAMES[0]);
    let start = harness.shas[1].clone();
    let work = harness.work_dir.join("make-retained");
    let maker = repo.allocate(&work, &start).unwrap();
    let mut n = 0;
    let retain_a_new_commit = || {
        n += 1;
        std::fs::write(work.join("retained-only"), format!("{n}\n")).unwrap();
        let sha = Sha::new(add_and_commit(&work, &format!("retained only {n}")));
        repo.retain_commits(&maker, "kill-test", std::slice::from_ref(&sha))
            .unwrap();
        sha
    };
    kill_at_every_step_of_reuse_at(&harness, &repo, &start, retain_a_new_commit, true);
}
