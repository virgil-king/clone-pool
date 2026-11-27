//! Paths a caller gives clone-pool relative to the current directory — a
//! clone's destination, a clone adopted or read back by path, a local
//! upstream, a local source or push remote — behave as their absolute
//! spellings do, though clone-pool hands them to git commands running inside
//! the mirror.

use clone_pool::{AllocatedClone, Pool, RemotePushOutcome, RepoPool, Sha};
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?} in {} failed: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `to` relative to the current directory, climbing out with `..` as far as
/// needed. `to` must be absolute and symlink-free.
fn relative_to_cwd(to: &Path) -> PathBuf {
    let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
    let from: Vec<_> = cwd.components().collect();
    let to_parts: Vec<_> = to.components().collect();
    let common = from
        .iter()
        .zip(&to_parts)
        .take_while(|(a, b)| a == b)
        .count();
    let mut out = PathBuf::new();
    for _ in common..from.len() {
        out.push("..");
    }
    out.extend(&to_parts[common..]);
    assert!(out.is_relative(), "fixture: {} is relative", out.display());
    out
}

/// `path` with `..` and symlinks resolved: a relative path made absolute
/// lexically keeps its `..` components.
fn same_place(path: &Path) -> PathBuf {
    path.canonicalize().unwrap()
}

fn relative_str(to: &Path) -> String {
    relative_to_cwd(to).to_str().unwrap().to_string()
}

struct Fixture {
    _tmp: TempDir,
    /// Symlink-free absolute path of `tmp`.
    dir: PathBuf,
    upstream: PathBuf,
    pool: RepoPool,
    base: String,
}

impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        let work = dir.join("work");
        git(&dir, &["init", "-b", "main", work.to_str().unwrap()]);
        commit(&work, "base");
        let upstream = dir.join("upstream.git");
        git(
            &dir,
            &[
                "clone",
                "--bare",
                work.to_str().unwrap(),
                upstream.to_str().unwrap(),
            ],
        );
        let pool = Pool::open(dir.join("pool")).repo("repo");
        let base = pool
            .init(upstream.to_str().unwrap(), Some("main"))
            .unwrap()
            .into_string();
        Self {
            _tmp: tmp,
            dir,
            upstream,
            pool,
            base,
        }
    }

    /// Commit in `clone` and retain the commit, through `pool`.
    fn commit_and_retain(&self, pool: &RepoPool, clone: &AllocatedClone) -> Sha {
        let sha = Sha::new(commit(clone.path(), "work"));
        pool.retain_commits(clone, "test", std::slice::from_ref(&sha))
            .unwrap();
        sha
    }

    fn mirror_has(&self, sha: &Sha) -> bool {
        Command::new("git")
            .args(["cat-file", "-e", &format!("{}^{{commit}}", sha.as_str())])
            .current_dir(self.pool.source_path())
            .status()
            .unwrap()
            .success()
    }
}

/// Commit a change in `dir`, returning the new commit id.
fn commit(dir: &Path, message: &str) -> String {
    std::fs::write(dir.join("file"), message).unwrap();
    git(dir, &["add", "."]);
    git(
        dir,
        &[
            "-c",
            "user.email=test@example.com",
            "-c",
            "user.name=Test",
            "commit",
            "--no-verify",
            "-m",
            message,
        ],
    );
    git(dir, &["rev-parse", "HEAD"])
}

#[test]
fn a_clone_allocated_at_a_relative_destination_retains_a_commit() {
    let fx = Fixture::new();
    let dest = relative_to_cwd(&fx.dir.join("clone"));
    let clone = fx.pool.allocate(&dest, &fx.base).unwrap();
    assert!(
        clone.path().is_absolute(),
        "the handle's path is absolute: {}",
        clone.path().display()
    );
    assert_eq!(same_place(clone.path()), fx.dir.join("clone"));

    let sha = fx.commit_and_retain(&fx.pool, &clone);
    assert!(fx.mirror_has(&sha));
    clone.release().unwrap();
}

#[test]
fn a_clone_adopted_through_a_relative_path_retains_a_commit() {
    let fx = Fixture::new();
    let path = fx.dir.join("clone");
    let _original = fx.pool.allocate(&path, &fx.base).unwrap();
    let adopted = fx.pool.adopt(relative_to_cwd(&path)).unwrap();
    assert!(adopted.path().is_absolute());
    assert_eq!(same_place(adopted.path()), path);

    let sha = fx.commit_and_retain(&fx.pool, &adopted);
    assert!(fx.mirror_has(&sha));
    adopted.release().unwrap();
}

#[test]
fn a_clone_read_back_with_a_relative_path_retains_a_commit() {
    let fx = Fixture::new();
    let path = fx.dir.join("clone");
    let clone = fx.pool.allocate(&path, &fx.base).unwrap();
    let mut saved = serde_json::to_value(&clone).unwrap();
    saved["path"] = serde_json::to_value(relative_to_cwd(&path)).unwrap();
    let read_back: AllocatedClone = serde_json::from_value(saved).unwrap();
    assert!(read_back.path().is_absolute());
    assert_eq!(same_place(read_back.path()), path);

    let sha = fx.commit_and_retain(&fx.pool, &read_back);
    assert!(fx.mirror_has(&sha));
    read_back.release().unwrap();
}

/// A second bare repository a step ahead of the pool's origin.
fn ahead_upstream(fx: &Fixture) -> (PathBuf, Sha) {
    let ahead = fx.dir.join("ahead.git");
    git(
        &fx.dir,
        &[
            "clone",
            "--bare",
            fx.upstream.to_str().unwrap(),
            ahead.to_str().unwrap(),
        ],
    );
    let work = fx.dir.join("ahead-work");
    git(
        &fx.dir,
        &["clone", ahead.to_str().unwrap(), work.to_str().unwrap()],
    );
    let tip = Sha::new(commit(&work, "ahead"));
    git(&work, &["push", "origin", "main"]);
    (ahead, tip)
}

#[test]
fn a_relative_local_upstream_resolves_and_allocates() {
    let fx = Fixture::new();
    let (ahead, tip) = ahead_upstream(&fx);
    let bound = fx.pool.clone().with_upstream(relative_str(&ahead));

    assert_eq!(bound.resolve("main").unwrap(), tip);
    let clone = bound.allocate(&fx.dir.join("clone"), "main").unwrap();
    assert_eq!(clone.head().unwrap(), tip);
    clone.release().unwrap();
}

#[test]
fn a_bound_handle_read_back_with_a_relative_upstream_resolves() {
    let fx = Fixture::new();
    let (ahead, tip) = ahead_upstream(&fx);
    let saved = serde_json::json!({
        "root": fx.pool.root(),
        "upstream": relative_str(&ahead),
    });
    let bound: RepoPool = serde_json::from_value(saved).unwrap();
    assert_eq!(bound, fx.pool.clone().with_upstream(relative_str(&ahead)));
    assert_eq!(bound.resolve("main").unwrap(), tip);
}

#[test]
fn a_clone_read_back_with_a_relative_upstream_reuses_at_its_tip() {
    let fx = Fixture::new();
    let (ahead, tip) = ahead_upstream(&fx);
    let clone = fx.pool.allocate(&fx.dir.join("clone"), &fx.base).unwrap();
    let mut saved = serde_json::to_value(&clone).unwrap();
    saved["upstream"] = serde_json::to_value(relative_str(&ahead)).unwrap();
    let read_back: AllocatedClone = serde_json::from_value(saved).unwrap();

    read_back.reuse_at("main").unwrap();
    assert_eq!(read_back.head().unwrap(), tip);
    read_back.release().unwrap();
}

#[test]
fn a_url_shaped_upstream_is_kept_as_given() {
    let fx = Fixture::new();
    for url in [
        "https://example.com/repo.git",
        "file:///srv/repo.git",
        "git@example.com:repo.git",
        "example.com:repo.git",
    ] {
        let bound = fx.pool.clone().with_upstream(url);
        let wire = serde_json::to_value(&bound).unwrap();
        assert_eq!(wire["upstream"], url, "{url} is kept");
    }
}

#[test]
fn a_pool_initialized_from_a_relative_source_fetches_from_it() {
    let fx = Fixture::new();
    let pool = Pool::open(fx.dir.join("pool2")).repo("repo");
    let base = pool
        .init(&relative_str(&fx.upstream), Some("main"))
        .unwrap();
    assert_eq!(base.as_str(), fx.base);

    let work = fx.dir.join("more");
    git(
        &fx.dir,
        &[
            "clone",
            fx.upstream.to_str().unwrap(),
            work.to_str().unwrap(),
        ],
    );
    let tip = Sha::new(commit(&work, "more"));
    git(&work, &["push", "origin", "main"]);
    assert_eq!(pool.ensure_branch("main").unwrap(), tip);
}

#[test]
fn a_retained_commit_pushes_to_a_relative_remote() {
    let fx = Fixture::new();
    let clone = fx.pool.allocate(&fx.dir.join("clone"), &fx.base).unwrap();
    let sha = fx.commit_and_retain(&fx.pool, &clone);
    let remote = fx.dir.join("remote.git");
    git(
        &fx.dir,
        &["init", "--bare", "-b", "main", remote.to_str().unwrap()],
    );

    let outcome = fx
        .pool
        .push_retained_branch_to_remote(&sha, &relative_str(&remote), "pushed")
        .unwrap();
    assert!(
        matches!(outcome, RemotePushOutcome::Pushed { .. }),
        "pushed: {outcome:?}"
    );
    assert_eq!(git(&remote, &["rev-parse", "pushed"]), sha.as_str());
    clone.release().unwrap();
}
