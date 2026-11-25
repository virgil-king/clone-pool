//! `AllocatedClone::stage_retained_namespace`: bring every commit retained
//! under a namespace — nested namespaces included — into a live clone, with
//! its retained ref, so whoever works in the clone can read any of them by
//! sha without fetching.

use clone_pool::{AllocatedClone, Pool, RepoPool, Sha};
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::TempDir;

fn run_git(dir: &Path, args: &[&str]) {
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
}

fn git_stdout(dir: &Path, args: &[&str]) -> String {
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

fn has_commit(dir: &Path, sha: &str) -> bool {
    Command::new("git")
        .args(["cat-file", "-e", &format!("{sha}^{{commit}}")])
        .current_dir(dir)
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The commits the clone's `refs/retained/**` refs point at, sorted.
fn retained_ref_targets(clone: &Path) -> Vec<String> {
    let mut targets: Vec<String> = git_stdout(
        clone,
        &["for-each-ref", "--format=%(objectname)", "refs/retained/"],
    )
    .lines()
    .map(str::to_string)
    .collect();
    targets.sort();
    targets
}

struct Fixture {
    tmp: TempDir,
    pool: RepoPool,
    base: String,
    /// A clone used only to author commits for retention.
    author: AllocatedClone,
}

impl Fixture {
    fn new() -> Self {
        Self::with_pool_path(|pool| pool)
    }

    /// [`Fixture::new`], opening the pool through `pool_path(absolute)`.
    fn with_pool_path(pool_path: impl FnOnce(PathBuf) -> PathBuf) -> Self {
        let tmp = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
        let bare = tmp.path().join("upstream.git");
        run_git(
            tmp.path(),
            &[
                "init",
                "--bare",
                "--initial-branch=main",
                bare.to_str().unwrap(),
            ],
        );
        let work = tmp.path().join("upstream-work");
        run_git(
            tmp.path(),
            &["clone", bare.to_str().unwrap(), work.to_str().unwrap()],
        );
        run_git(&work, &["config", "user.email", "test@example.com"]);
        run_git(&work, &["config", "user.name", "Test"]);
        run_git(&work, &["checkout", "-B", "main"]);
        std::fs::write(work.join("README.md"), "# initial\n").unwrap();
        run_git(&work, &["add", "."]);
        run_git(&work, &["commit", "--no-verify", "-m", "initial"]);
        run_git(&work, &["push", "-u", "origin", "main"]);
        let pool =
            Pool::open(pool_path(tmp.path().canonicalize().unwrap().join("pool"))).repo("repo");
        let base = pool
            .init(bare.to_str().unwrap(), Some("main"))
            .unwrap()
            .into_string();
        let author = pool.allocate(&tmp.path().join("author"), &base).unwrap();
        run_git(author.path(), &["config", "user.email", "test@example.com"]);
        run_git(author.path(), &["config", "user.name", "Test"]);
        Self {
            tmp,
            pool,
            base,
            author,
        }
    }

    /// Commit `name` in the authoring clone and retain it under `namespace`.
    fn retain(&self, namespace: &str, name: &str) -> String {
        let dir = self.author.path();
        std::fs::write(dir.join(format!("{name}.txt")), format!("{name}\n")).unwrap();
        run_git(dir, &["add", "."]);
        run_git(dir, &["commit", "--no-verify", "-m", name]);
        let sha = git_stdout(dir, &["rev-parse", "HEAD"]);
        self.pool
            .retain_commits(&self.author, namespace, &[Sha::new(sha.clone())])
            .unwrap();
        sha
    }

    fn allocate(&self, name: &str) -> AllocatedClone {
        self.pool
            .allocate(&self.tmp.path().join(name), &self.base)
            .unwrap()
    }
}

/// A namespace's retained commits — its own and those of every namespace
/// nested under it — arrive in the clone with their refs. Other namespaces'
/// do not, including one whose name merely starts the same way.
#[test]
fn a_namespace_and_everything_nested_under_it_is_staged_and_nothing_else() {
    let fx = Fixture::new();
    // Allocated first, so none of the commits below is in its object store
    // by way of the hard links a fresh clone starts with.
    let working = fx.allocate("working");

    let own = fx.retain("proj/pr-1", "own");
    let nested = fx.retain("proj/sub/pr-2", "nested");
    let other = fx.retain("other/pr-3", "other");
    let lookalike = fx.retain("proj2/pr-4", "lookalike");
    for sha in [&own, &nested, &other, &lookalike] {
        assert!(
            !has_commit(working.path(), sha),
            "precondition: not yet staged"
        );
    }

    let staged = working.stage_retained_namespace("proj").unwrap();

    assert_eq!(staged, 2, "two refs live under `proj`");
    assert!(has_commit(working.path(), &own));
    assert!(has_commit(working.path(), &nested));
    assert!(
        !has_commit(working.path(), &other),
        "another namespace's commit"
    );
    assert!(
        !has_commit(working.path(), &lookalike),
        "a namespace that only shares a name prefix is another namespace"
    );
    let mut expected = vec![own, nested];
    expected.sort();
    assert_eq!(retained_ref_targets(working.path()), expected);
}

/// Nothing retained under the namespace: nothing to stage, and not an error.
#[test]
fn a_namespace_with_nothing_retained_stages_nothing() {
    let fx = Fixture::new();
    fx.retain("other/pr-1", "other");
    let working = fx.allocate("working");

    assert_eq!(working.stage_retained_namespace("proj").unwrap(), 0);
    assert_eq!(retained_ref_targets(working.path()), Vec::<String>::new());
}

/// Staging again brings the clone in line with the namespace as it is now:
/// a commit retained since arrives, and a ref dropped since goes.
#[test]
fn staging_again_follows_the_namespace() {
    let fx = Fixture::new();
    let working = fx.allocate("working");
    let first = fx.retain("proj/pr-1", "first");
    let dropped = fx.retain("proj/pr-2", "dropped");
    assert_eq!(working.stage_retained_namespace("proj").unwrap(), 2);

    fx.pool.drop_retained("proj/pr-2").unwrap();
    let later = fx.retain("proj/pr-3", "later");
    assert_eq!(working.stage_retained_namespace("proj").unwrap(), 2);

    let mut expected = vec![first, later];
    expected.sort();
    assert_eq!(
        retained_ref_targets(working.path()),
        expected,
        "the clone's retained refs match the namespace's, without {dropped}"
    );
}

/// Staged refs belong to the allocation that staged them: release strips
/// them, so the next user of the recycled clone starts without them.
#[test]
fn release_strips_staged_refs() {
    let fx = Fixture::new();
    fx.retain("proj/pr-1", "own");
    let working = fx.allocate("working");
    assert_eq!(working.stage_retained_namespace("proj").unwrap(), 1);
    working.release().unwrap();

    let next = fx.allocate("next");
    assert_eq!(
        retained_ref_targets(next.path()),
        Vec::<String>::new(),
        "a recycled clone carries no retained refs"
    );
}

/// A namespace git cannot name is refused, as `retain_commits` refuses it.
#[test]
fn an_illegal_namespace_is_refused() {
    let fx = Fixture::new();
    let working = fx.allocate("working");
    assert!(working.stage_retained_namespace("proj/../x").is_err());
    assert!(working.stage_retained_namespace("").is_err());
}

/// `to` expressed relative to `from`, climbing out of `from` with `..` as far
/// as needed. Both must be absolute, symlink-free paths.
fn relative_path(from: &Path, to: &Path) -> PathBuf {
    let from: Vec<_> = from.components().collect();
    let to: Vec<_> = to.components().collect();
    let common = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in common..from.len() {
        out.push("..");
    }
    out.extend(&to[common..]);
    out
}

/// A pool opened through a relative path stages like any other: the mirror is
/// handed to git as a path that does not depend on the clone it runs in. The
/// same holds for staging one commit.
#[test]
fn a_pool_opened_through_a_relative_path_stages() {
    let fx = Fixture::with_pool_path(|pool| {
        let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
        let relative = relative_path(&cwd, &pool);
        assert!(relative.is_relative(), "fixture: the pool path is relative");
        relative
    });
    let working = fx.allocate("working");
    let own = fx.retain("proj/pr-1", "own");

    assert_eq!(working.stage_retained_namespace("proj").unwrap(), 1);
    assert!(has_commit(working.path(), &own));

    let other = fx.allocate("other");
    let single = fx.retain("solo/pr-1", "single");
    assert!(other
        .stage_retained_commit(&Sha::new(single.clone()))
        .unwrap());
    assert!(has_commit(other.path(), &single));
}

/// Two namespaces staged into one clone: each count is that namespace's own,
/// and staging one never removes the other's refs.
#[test]
fn staging_one_namespace_leaves_another_in_place() {
    let fx = Fixture::new();
    let working = fx.allocate("working");
    let a = fx.retain("alpha/pr-1", "a");
    let b1 = fx.retain("beta/pr-1", "b1");
    let b2 = fx.retain("beta/pr-2", "b2");

    assert_eq!(working.stage_retained_namespace("alpha").unwrap(), 1);
    assert_eq!(working.stage_retained_namespace("beta").unwrap(), 2);
    assert_eq!(working.stage_retained_namespace("alpha").unwrap(), 1);

    let mut expected = vec![a, b1, b2];
    expected.sort();
    assert_eq!(retained_ref_targets(working.path()), expected);
}

/// A namespace whose component differs only by a comma is another namespace:
/// the encoding doubles a literal comma, so `proj,x` never falls under `proj`.
#[test]
fn a_comma_lookalike_is_another_namespace() {
    let fx = Fixture::new();
    let working = fx.allocate("working");
    let own = fx.retain("proj/pr-1", "own");
    let lookalike = fx.retain("proj,x/pr-1", "lookalike");

    assert_eq!(working.stage_retained_namespace("proj").unwrap(), 1);
    assert!(has_commit(working.path(), &own));
    assert!(!has_commit(working.path(), &lookalike));
}

/// The pool's umbrella directory relative to the current directory.
fn relative_to_cwd(path: &Path) -> PathBuf {
    let cwd = std::env::current_dir().unwrap().canonicalize().unwrap();
    let relative = relative_path(&cwd, path);
    assert!(relative.is_relative(), "fixture: the path is relative");
    relative
}

/// A `Pool` read back from a relative path — a config a caller saved, say —
/// stages like one opened from it.
#[test]
fn a_pool_read_back_from_a_relative_path_stages() {
    let fx = Fixture::new();
    let own = fx.retain("proj/pr-1", "own");
    let pool_dir = fx.pool.root().parent().unwrap().to_path_buf();
    let relative = relative_to_cwd(&pool_dir);
    let json = serde_json::to_string(&relative).unwrap();
    let pool: Pool = serde_json::from_str(&json).unwrap();
    assert!(
        pool.root().is_absolute(),
        "the pool reads back with an absolute root: {}",
        pool.root().display()
    );
    assert_eq!(pool, Pool::open(&relative), "read back is opened");

    let working = pool
        .repo("repo")
        .allocate(&fx.tmp.path().join("working"), &fx.base)
        .unwrap();
    assert_eq!(working.stage_retained_namespace("proj").unwrap(), 1);
    assert!(has_commit(working.path(), &own));
}

/// A clone handle read back with a relative pool root — saved by a process
/// that opened its pool through a relative path — stages like any other.
#[test]
fn a_clone_handle_read_back_with_a_relative_pool_root_stages() {
    let fx = Fixture::new();
    let own = fx.retain("proj/pr-1", "own");
    let working = fx.allocate("working");
    let mut saved = serde_json::to_value(&working).unwrap();
    saved["repo_root"] = serde_json::to_value(relative_to_cwd(fx.pool.root())).unwrap();
    let read_back: AllocatedClone = serde_json::from_value(saved).unwrap();
    let root = serde_json::to_value(&read_back).unwrap()["repo_root"].clone();
    assert!(
        Path::new(root.as_str().unwrap()).is_absolute(),
        "the handle reads back with an absolute pool root: {root}"
    );

    assert_eq!(read_back.stage_retained_namespace("proj").unwrap(), 1);
    assert!(has_commit(read_back.path(), &own));
}
