//! End-to-end CLI coverage for the commands that keep and move commits
//! through a pool: `retain`, `stage`, `push`, `drop` and `reachable`, run
//! against the built `clone-pool` binary.
//!
//! The scenarios follow two agents handing work over: one retains its
//! commit under a namespace and reports the sha, the other stages it into
//! its own clone, merges, retains the result and pushes it to an upstream
//! topic branch.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn git(dir: &Path, args: &[&str]) -> String {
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
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

fn git_ok(dir: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap()
        .status
        .success()
}

fn commit_file(dir: &Path, file: &str, contents: &str) -> String {
    std::fs::write(dir.join(file), contents).unwrap();
    git(dir, &["add", file]);
    git(
        dir,
        &[
            "-c",
            "user.email=t@t.com",
            "-c",
            "user.name=t",
            "commit",
            "-q",
            "-m",
            file,
        ],
    );
    git(dir, &["rev-parse", "HEAD"])
}

struct Fixture {
    tmp: tempfile::TempDir,
    upstream: PathBuf,
    pool: PathBuf,
    base: String,
}

impl Fixture {
    /// A bare upstream with one commit on `main`, and a pool built from it.
    fn new() -> Fixture {
        let tmp = tempfile::TempDir::new().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir(&src).unwrap();
        git(&src, &["init", "-q", "-b", "main"]);
        let base = commit_file(&src, "file.txt", "hi\n");
        let upstream = tmp.path().join("upstream.git");
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                "--bare",
                src.to_str().unwrap(),
                upstream.to_str().unwrap(),
            ],
        );
        let pool = tmp.path().join("pool");
        let f = Fixture {
            tmp,
            upstream,
            pool,
            base,
        };
        f.ok(&["add", &f.pool_str(), "repo", f.upstream.to_str().unwrap()]);
        f
    }

    fn pool_str(&self) -> String {
        self.pool.to_str().unwrap().to_string()
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_clone-pool"))
            .args(args)
            .current_dir(self.tmp.path())
            .env("CLONE_POOL_STATE_DIR", self.tmp.path().join("state"))
            .output()
            .unwrap()
    }

    /// Run the CLI, assert success, return trimmed stdout.
    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "clone-pool {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// Run the CLI, assert exit code 1, return (stdout, stderr).
    fn fails(&self, args: &[&str]) -> (String, String) {
        let out = self.run(args);
        assert_eq!(
            out.status.code(),
            Some(1),
            "clone-pool {args:?} should have failed; stdout: {} stderr: {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        (
            String::from_utf8(out.stdout).unwrap().trim().to_string(),
            String::from_utf8(out.stderr).unwrap().trim().to_string(),
        )
    }

    fn acquire(&self, dir: &str, commit: &str) -> PathBuf {
        let dest = self.tmp.path().join(dir);
        self.ok(&[
            "acquire",
            &self.pool_str(),
            "repo",
            dest.to_str().unwrap(),
            "--commit",
            commit,
        ]);
        dest
    }

    fn release(&self, clone: &Path) {
        self.ok(&["release", clone.to_str().unwrap(), &self.pool_str(), "repo"]);
    }

    fn retain(&self, clone: &Path, namespace: &str, extra: &[&str]) -> String {
        let pool = self.pool_str();
        let mut args = vec![
            "retain",
            clone.to_str().unwrap(),
            &pool,
            "repo",
            "--namespace",
            namespace,
        ];
        args.extend_from_slice(extra);
        self.ok(&args)
    }

    fn reachable(&self, sha: &str) -> Output {
        self.run(&["reachable", &self.pool_str(), "repo", sha])
    }

    fn upstream_tip(&self, branch: &str) -> Option<String> {
        let out = Command::new("git")
            .args(["rev-parse", "--verify", &format!("refs/heads/{branch}")])
            .current_dir(&self.upstream)
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8(out.stdout).unwrap().trim().to_string())
    }
}

#[test]
fn retained_head_outlives_release_and_can_be_acquired_again() {
    let f = Fixture::new();
    let clone = f.acquire("a", &f.base);
    let work = commit_file(&clone, "a.txt", "a\n");

    let printed = f.retain(&clone, "lead/child", &[]);
    assert_eq!(printed, work, "retain defaults to HEAD and prints its sha");
    f.release(&clone);

    assert!(f.reachable(&work).status.success());
    let again = f.acquire("a2", &work);
    assert_eq!(git(&again, &["rev-parse", "HEAD"]), work);
}

#[test]
fn retain_takes_several_commits_and_refuses_one_the_clone_lacks() {
    let f = Fixture::new();
    let clone = f.acquire("a", &f.base);
    let first = commit_file(&clone, "1.txt", "1\n");
    let second = commit_file(&clone, "2.txt", "2\n");

    let printed = f.retain(&clone, "ns", &["--commit", &first, "--commit", "HEAD"]);
    assert_eq!(printed, format!("{first}\n{second}"));

    let (_, err) = f.fails(&[
        "retain",
        clone.to_str().unwrap(),
        &f.pool_str(),
        "repo",
        "--namespace",
        "ns",
        "--commit",
        "0123456789012345678901234567890123456789",
    ]);
    assert!(!err.is_empty());
}

#[test]
fn retain_warns_that_uncommitted_changes_are_not_kept() {
    let f = Fixture::new();
    let clone = f.acquire("a", &f.base);
    std::fs::write(clone.join("file.txt"), "edited\n").unwrap();
    let out = f.run(&[
        "retain",
        clone.to_str().unwrap(),
        &f.pool_str(),
        "repo",
        "--namespace",
        "ns",
    ]);
    assert!(out.status.success());
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("uncommitted"), "stderr: {err}");
}

#[test]
fn a_retained_commit_is_staged_into_another_clone_by_sha() {
    let f = Fixture::new();
    // The lead's clone exists before the child's commit does, so only
    // staging can bring it in.
    let lead = f.acquire("lead", &f.base);
    let child = f.acquire("child", &f.base);
    let work = commit_file(&child, "child.txt", "c\n");
    f.retain(&child, "lead/child", &[]);
    f.release(&child);

    assert!(!git_ok(&lead, &["cat-file", "-e", &work]));
    assert_eq!(
        f.ok(&[
            "stage",
            lead.to_str().unwrap(),
            &f.pool_str(),
            "repo",
            "--commit",
            &work
        ]),
        work
    );
    assert!(git_ok(&lead, &["cat-file", "-e", &work]));
    assert_eq!(git(&lead, &["rev-parse", "HEAD"]), f.base, "HEAD stays put");
}

#[test]
fn staging_a_commit_the_pool_does_not_hold_fails() {
    let f = Fixture::new();
    let lead = f.acquire("lead", &f.base);
    f.fails(&[
        "stage",
        lead.to_str().unwrap(),
        &f.pool_str(),
        "repo",
        "--commit",
        "0123456789012345678901234567890123456789",
    ]);
    // An abbreviation is refused rather than guessed at.
    f.fails(&[
        "stage",
        lead.to_str().unwrap(),
        &f.pool_str(),
        "repo",
        "--commit",
        &f.base[..12],
    ]);
}

#[test]
fn staging_a_namespace_brings_it_and_its_nested_namespaces() {
    let f = Fixture::new();
    let lead = f.acquire("lead", &f.base);
    let child = f.acquire("child", &f.base);
    let one = commit_file(&child, "1.txt", "1\n");
    f.retain(&child, "lead/one", &[]);
    let two = commit_file(&child, "2.txt", "2\n");
    f.retain(&child, "lead/one/sub", &[]);
    let other = commit_file(&child, "3.txt", "3\n");
    f.retain(&child, "elsewhere", &[]);
    f.release(&child);

    let printed = f.ok(&[
        "stage",
        lead.to_str().unwrap(),
        &f.pool_str(),
        "repo",
        "--namespace",
        "lead",
    ]);
    assert_eq!(printed, "2");
    assert!(git_ok(&lead, &["cat-file", "-e", &one]));
    assert!(git_ok(&lead, &["cat-file", "-e", &two]));
    assert!(!git_ok(&lead, &["cat-file", "-e", &other]));
}

#[test]
fn stage_needs_exactly_one_of_namespace_or_commit() {
    let f = Fixture::new();
    let lead = f.acquire("lead", &f.base);
    let out = f.run(&["stage", lead.to_str().unwrap(), &f.pool_str(), "repo"]);
    assert_eq!(out.status.code(), Some(2));
    let out = f.run(&[
        "stage",
        lead.to_str().unwrap(),
        &f.pool_str(),
        "repo",
        "--namespace",
        "x",
        "--commit",
        &f.base,
    ]);
    assert_eq!(out.status.code(), Some(2));
}

/// The receiver's half of a hand-off: stage the child's sha, merge it,
/// retain the result, push it to a topic branch that does not exist yet,
/// then advance that branch.
#[test]
fn push_creates_a_topic_branch_then_fast_forwards_it_and_records_the_ledger() {
    let f = Fixture::new();
    let child = f.acquire("child", &f.base);
    let work = commit_file(&child, "child.txt", "c\n");
    f.retain(&child, "lead/child", &[]);
    f.release(&child);

    let lead = f.acquire("lead", &f.base);
    f.ok(&[
        "stage",
        lead.to_str().unwrap(),
        &f.pool_str(),
        "repo",
        "--commit",
        &work,
    ]);
    git(&lead, &["merge", "-q", "--ff-only", &work]);
    let merged = f.retain(&lead, "lead", &[]);
    assert_eq!(merged, work);

    let out = f.ok(&[
        "push",
        &f.pool_str(),
        "repo",
        "--commit",
        &merged,
        "--branch",
        "topic",
    ]);
    assert!(out.starts_with("created "), "{out}");
    assert_eq!(f.upstream_tip("topic").as_deref(), Some(merged.as_str()));

    // Pushing the same commit again is a no-op.
    let out = f.ok(&[
        "push",
        &f.pool_str(),
        "repo",
        "--commit",
        &merged,
        "--branch",
        "topic",
    ]);
    assert!(out.starts_with("already-at-tip "), "{out}");

    // Advance the topic branch.
    let next = commit_file(&lead, "lead.txt", "l\n");
    f.retain(&lead, "lead", &[]);
    let out = f.ok(&[
        "push",
        &f.pool_str(),
        "repo",
        "--commit",
        &next,
        "--branch",
        "topic",
    ]);
    assert!(out.starts_with("pushed "), "{out}");
    assert!(out.contains(&merged), "reports the previous tip: {out}");
    assert_eq!(f.upstream_tip("topic").as_deref(), Some(next.as_str()));
    f.release(&lead);

    // The ledger keeps the pushed commits after their namespaces go.
    f.ok(&["drop", &f.pool_str(), "repo", "--namespace", "lead"]);
    assert!(f.reachable(&merged).status.success());
    assert!(f.reachable(&next).status.success());
    assert_eq!(f.upstream_tip("main").as_deref(), Some(f.base.as_str()));
}

#[test]
fn push_refuses_a_commit_that_does_not_fast_forward_the_branch() {
    let f = Fixture::new();
    let a = f.acquire("a", &f.base);
    let left = commit_file(&a, "left.txt", "l\n");
    f.retain(&a, "ns", &[]);
    f.release(&a);
    let b = f.acquire("b", &f.base);
    let right = commit_file(&b, "right.txt", "r\n");
    f.retain(&b, "ns", &[]);
    f.release(&b);

    f.ok(&[
        "push",
        &f.pool_str(),
        "repo",
        "--commit",
        &left,
        "--branch",
        "topic",
    ]);
    let (out, _) = f.fails(&[
        "push",
        &f.pool_str(),
        "repo",
        "--commit",
        &right,
        "--branch",
        "topic",
    ]);
    assert!(out.starts_with("not-fast-forward "), "{out}");
    assert_eq!(f.upstream_tip("topic").as_deref(), Some(left.as_str()));
}

#[test]
fn push_refuses_a_commit_the_pool_does_not_hold() {
    let f = Fixture::new();
    f.fails(&[
        "push",
        &f.pool_str(),
        "repo",
        "--commit",
        "0123456789012345678901234567890123456789",
        "--branch",
        "topic",
    ]);
    assert_eq!(f.upstream_tip("topic"), None);
}

#[test]
fn drop_releases_a_namespace_and_everything_nested_in_it() {
    let f = Fixture::new();
    let clone = f.acquire("a", &f.base);
    let one = commit_file(&clone, "1.txt", "1\n");
    f.retain(&clone, "root/child", &[]);
    let two = commit_file(&clone, "2.txt", "2\n");
    f.retain(&clone, "root/child/grandchild", &[]);
    let kept = commit_file(&clone, "3.txt", "3\n");
    f.retain(&clone, "rootless", &[]);
    f.release(&clone);

    f.ok(&["drop", &f.pool_str(), "repo", "--namespace", "root"]);
    for gone in [&one, &two] {
        let out = f.reachable(gone);
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "not-held");
    }
    let out = f.reachable(&kept);
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "held");

    // Dropping again is a no-op.
    f.ok(&["drop", &f.pool_str(), "repo", "--namespace", "root"]);
}

#[test]
fn an_illegal_namespace_is_refused() {
    let f = Fixture::new();
    let clone = f.acquire("a", &f.base);
    commit_file(&clone, "1.txt", "1\n");
    for ns in ["", "a//b", "a b", "../x"] {
        f.fails(&[
            "retain",
            clone.to_str().unwrap(),
            &f.pool_str(),
            "repo",
            "--namespace",
            ns,
        ]);
        f.fails(&["drop", &f.pool_str(), "repo", "--namespace", ns]);
    }
}

/// The skill's recovery from `not-fast-forward`: bring the branch's tip in
/// with `ensure` and `stage`, merge it, retain the merge and push again.
#[test]
fn a_push_that_lost_to_another_recovers_by_merging_the_branch_tip() {
    let f = Fixture::new();
    let mine = f.acquire("mine", &f.base);
    let theirs = f.acquire("theirs", &f.base);
    let their_work = commit_file(&theirs, "theirs.txt", "t\n");
    f.retain(&theirs, "them", &[]);
    f.ok(&[
        "push",
        &f.pool_str(),
        "repo",
        "--commit",
        &their_work,
        "--branch",
        "topic",
    ]);
    f.release(&theirs);

    let my_work = commit_file(&mine, "mine.txt", "m\n");
    f.retain(&mine, "me", &[]);
    let (out, _) = f.fails(&[
        "push",
        &f.pool_str(),
        "repo",
        "--commit",
        &my_work,
        "--branch",
        "topic",
    ]);
    assert!(out.starts_with("not-fast-forward "), "{out}");

    let tip = f.ok(&["ensure", &f.pool_str(), "repo", "--branch", "topic"]);
    assert_eq!(tip, their_work);
    f.ok(&[
        "stage",
        mine.to_str().unwrap(),
        &f.pool_str(),
        "repo",
        "--commit",
        &tip,
    ]);
    git(
        &mine,
        &[
            "-c",
            "user.email=t@t.com",
            "-c",
            "user.name=t",
            "merge",
            "-q",
            "--no-edit",
            &tip,
        ],
    );
    let merged = f.retain(&mine, "me", &[]);
    let out = f.ok(&[
        "push",
        &f.pool_str(),
        "repo",
        "--commit",
        &merged,
        "--branch",
        "topic",
    ]);
    assert!(out.starts_with("pushed "), "{out}");
    assert_eq!(f.upstream_tip("topic").as_deref(), Some(merged.as_str()));
    f.release(&mine);
}

/// A branch someone advanced outside the pool: `ensure` lands its tip in
/// the mirror, unretained, and `stage` can still bring it into a clone.
#[test]
fn a_branch_tip_landed_by_ensure_can_be_staged_though_not_retained() {
    let f = Fixture::new();
    let mine = f.acquire("mine", &f.base);

    let outside = f.tmp.path().join("outside");
    git(
        f.tmp.path(),
        &[
            "clone",
            "-q",
            f.upstream.to_str().unwrap(),
            outside.to_str().unwrap(),
        ],
    );
    let tip = commit_file(&outside, "outside.txt", "o\n");
    git(&outside, &["push", "-q", "origin", "HEAD:refs/heads/topic"]);

    assert_eq!(
        f.ok(&["ensure", &f.pool_str(), "repo", "--branch", "topic"]),
        tip
    );
    assert_eq!(f.reachable(&tip).status.code(), Some(1), "not retained");
    f.ok(&[
        "stage",
        mine.to_str().unwrap(),
        &f.pool_str(),
        "repo",
        "--commit",
        &tip,
    ]);
    assert!(git_ok(&mine, &["cat-file", "-e", &tip]));
}

#[test]
fn staging_an_empty_namespace_warns() {
    let f = Fixture::new();
    let lead = f.acquire("lead", &f.base);
    let out = f.run(&[
        "stage",
        lead.to_str().unwrap(),
        &f.pool_str(),
        "repo",
        "--namespace",
        "nobody",
    ]);
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "0");
    assert!(String::from_utf8_lossy(&out.stderr).contains("nothing is retained"));
}

#[test]
fn push_to_an_unreachable_upstream_fails_without_an_outcome_line() {
    let f = Fixture::new();
    let clone = f.acquire("a", &f.base);
    let work = commit_file(&clone, "a.txt", "a\n");
    f.retain(&clone, "ns", &[]);
    f.release(&clone);
    std::fs::rename(&f.upstream, f.tmp.path().join("moved.git")).unwrap();
    let (out, err) = f.fails(&[
        "push",
        &f.pool_str(),
        "repo",
        "--commit",
        &work,
        "--branch",
        "topic",
    ]);
    assert!(out.is_empty(), "{out}");
    assert!(err.starts_with("error:"), "{err}");
}
