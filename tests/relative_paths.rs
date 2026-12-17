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
    // A `..` in the spelling, wherever the temporary directory sits
    // relative to the current directory.
    std::fs::create_dir(fx.dir.join("sub")).unwrap();
    let relative = relative_to_cwd(&fx.dir).join("sub/../clone");
    let read_back = read_back_at(&clone, &relative);
    assert!(read_back.path().is_absolute());
    assert_eq!(same_place(read_back.path()), path);

    let sha = fx.commit_and_retain(&fx.pool, &read_back);
    assert!(fx.mirror_has(&sha));
    read_back.release().unwrap();
}

/// `clone` written out with `path` in place of its own, and read back.
fn read_back_at(clone: &AllocatedClone, path: &Path) -> AllocatedClone {
    let mut saved = serde_json::to_value(clone).unwrap();
    saved["path"] = serde_json::to_value(path).unwrap();
    serde_json::from_value(saved).unwrap()
}

#[test]
fn a_clone_read_back_through_a_symlinked_parent_holds_its_physical_path() {
    let fx = Fixture::new();
    let path = fx.dir.join("nested/clone");
    let clone = fx.pool.allocate(&path, &fx.base).unwrap();
    std::os::unix::fs::symlink(fx.dir.join("nested"), fx.dir.join("alias")).unwrap();
    let read_back = read_back_at(&clone, &relative_to_cwd(&fx.dir).join("alias/clone"));
    assert_eq!(read_back.path(), path);
    assert_eq!(read_back, clone);
    read_back.release().unwrap();
}

#[test]
fn a_clone_read_back_through_a_relative_alias_abandons_its_allocation() {
    let fx = Fixture::new();
    let path = fx.dir.join("clone");
    let clone = fx.pool.allocate(&path, &fx.base).unwrap();
    std::os::unix::fs::symlink(&fx.dir, fx.dir.join("alias")).unwrap();
    let read_back = read_back_at(&clone, &relative_to_cwd(&fx.dir).join("alias/clone"));
    std::fs::remove_dir_all(&path).unwrap();
    read_back.abandon().unwrap();
    fx.pool
        .allocate(&path, &fx.base)
        .unwrap()
        .release()
        .unwrap();
}

#[test]
fn a_clone_read_back_with_an_unresolvable_path_says_to_adopt_it_again() {
    let fx = Fixture::new();
    let path = fx.dir.join("clone");
    let clone = fx.pool.allocate(&path, &fx.base).unwrap();
    let read_back = read_back_at(&clone, &relative_to_cwd(&path).join("sub/.."));
    let err = read_back.clone().release().unwrap_err().to_string();
    assert!(err.contains("adopt the clone again"), "{err}");
    let err = read_back.abandon().unwrap_err().to_string();
    assert!(err.contains("adopt the clone again"), "{err}");
    fx.pool.adopt(&path).unwrap().release().unwrap();
}

#[test]
fn a_clone_read_back_after_its_parent_moved_keeps_its_recorded_path() {
    let fx = Fixture::new();
    let jobs = fx.dir.join("jobs");
    let path = jobs.join("job");
    let clone = fx.pool.allocate(&path, &fx.base).unwrap();
    let saved = fx.dir.join("saved");
    std::fs::rename(&jobs, &saved).unwrap();
    std::os::unix::fs::symlink(&saved, &jobs).unwrap();
    let read_back = read_back_at(&clone, &path);
    assert_eq!(read_back.path(), path);
    let err = read_back.clone().release().unwrap_err().to_string();
    assert!(err.contains("allocation path mismatch"), "{err}");
    let err = read_back.clone().abandon().unwrap_err().to_string();
    assert!(err.contains("allocation path mismatch"), "{err}");
    let err = clone.clone().release().unwrap_err().to_string();
    assert!(err.contains("allocation path mismatch"), "{err}");
    std::fs::remove_file(&jobs).unwrap();
    std::fs::rename(&saved, &jobs).unwrap();
    read_back.release().unwrap();
}

#[test]
fn a_clone_read_back_with_a_trailing_slash_releases() {
    let fx = Fixture::new();
    let path = fx.dir.join("clone");
    let clone = fx.pool.allocate(&path, &fx.base).unwrap();
    let read_back = read_back_at(&clone, Path::new(&format!("{}/", path.display())));
    assert_eq!(read_back.path().as_os_str(), path.as_os_str());
    read_back.release().unwrap();
}

#[test]
fn a_handle_without_an_allocation_record_says_to_adopt_the_clone_again() {
    let fx = Fixture::new();
    let path = fx.dir.join("clone");
    let clone = fx.pool.allocate(&path, &fx.base).unwrap();
    let stale = clone.clone();
    clone.release().unwrap();
    let err = stale.reset_to(&fx.base).unwrap_err().to_string();
    assert!(err.contains("adopt the clone again"), "{err}");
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

#[test]
fn physical_discard_does_not_reset_a_lexical_alias() {
    let f = Fixture::new();
    let allocated = f.dir.join("job");
    f.pool.allocate(&allocated, &f.base).unwrap();
    let external = f.dir.join("external");
    std::fs::create_dir_all(external.join("sub")).unwrap();
    std::os::unix::fs::symlink(external.join("sub"), f.dir.join("link")).unwrap();
    git(&external, &["clone", f.upstream.to_str().unwrap(), "job"]);
    let edit = external.join("job/file");
    std::fs::write(&edit, "private").unwrap();
    let alias = relative_to_cwd(&f.dir).join("link/../job");
    let result = f.pool.adopt(&alias).and_then(|c| c.discard_changes());
    assert_eq!(std::fs::read_to_string(edit).unwrap(), "private");
    assert!(result.is_err());
    assert!(f.pool.discard(&alias).is_err());
    f.pool.adopt(allocated).unwrap().release().unwrap();
}

#[test]
fn physical_reclaim_skips_a_symlink_escape() {
    let f = Fixture::new();
    let scope = f.dir.join("scope");
    std::fs::create_dir(&scope).unwrap();
    std::os::unix::fs::symlink(&f.dir, scope.join("link")).unwrap();
    let dest = scope.join("link/nested/job");
    f.pool.allocate(&dest, &f.base).unwrap();
    let edit = f.dir.join("nested/job/file");
    std::fs::write(&edit, "private").unwrap();
    let count = f.pool.reclaim_in(&scope).unwrap();
    assert_eq!(std::fs::read_to_string(edit).unwrap(), "private");
    assert_eq!(count, 0);
    assert_eq!(
        f.pool
            .reclaim_in(&relative_to_cwd(&scope).join("link/nested"))
            .unwrap(),
        1
    );
}

#[test]
fn physical_replacement_is_never_cleaned_or_removed() {
    for swap in ["directory", "leaf", "parent"] {
        let f = Fixture::new();
        let jobs = f.dir.join("jobs");
        let dest = jobs.join("job");
        let held = f.pool.allocate(&dest, &f.base).unwrap();
        let saved = f.dir.join("saved");
        std::fs::rename(&jobs, &saved).unwrap();
        let external = f.dir.join("external");
        std::fs::create_dir(&external).unwrap();
        match swap {
            "directory" => std::fs::create_dir(&jobs).unwrap(),
            "leaf" => {
                std::fs::create_dir(&jobs).unwrap();
                std::os::unix::fs::symlink(external.join("job"), &dest).unwrap();
            }
            _ => std::os::unix::fs::symlink(&external, &jobs).unwrap(),
        }
        let replacement = if swap == "directory" {
            &jobs
        } else {
            &external
        };
        git(replacement, &["clone", f.upstream.to_str().unwrap(), "job"]);
        let edit = replacement.join("job/file");
        std::fs::write(&edit, "private").unwrap();
        assert!(held.discard_changes().is_err());
        assert!(held.reset_to(&f.base).is_err());
        assert!(held.reuse_at(&f.base).is_err());
        assert!(held.release().is_err());
        assert!(f.pool.adopt(&dest).is_err());
        assert!(f.pool.discard(&dest).is_err());
        assert!(f.pool.reclaim_in(&f.dir).is_err());
        assert_eq!(std::fs::read_to_string(edit).unwrap(), "private");
        std::fs::rename(jobs, f.dir.join("replacement")).unwrap();
        std::fs::rename(saved, f.dir.join("jobs")).unwrap();
        f.pool.adopt(dest).unwrap().release().unwrap();
    }
}

#[test]
fn physical_missing_destination_and_recycled_handle() {
    let f = Fixture::new();
    let alias = f.dir.join("alias");
    std::os::unix::fs::symlink(&f.dir, &alias).unwrap();
    let relative = relative_to_cwd(&alias).join("nested/job");
    let dest = f.dir.join("nested/job");
    let old = f.pool.allocate(&relative, &f.base).unwrap();
    assert_eq!(old.path(), dest);
    f.pool.adopt(&dest).unwrap().release().unwrap();
    f.pool.allocate(&dest, &f.base).unwrap();
    std::fs::write(dest.join("file"), "new job").unwrap();
    assert!(old.discard_changes().is_err());
    assert_eq!(
        std::fs::read_to_string(dest.join("file")).unwrap(),
        "new job"
    );
    std::fs::remove_dir_all(f.dir.join("nested")).unwrap();
    assert!(f.pool.allocate(&relative, &f.base).is_err());
    f.pool.discard(&relative).unwrap();
    f.pool.allocate(&dest, &f.base).unwrap();
    std::fs::remove_dir_all(&dest).unwrap();
    assert_eq!(f.pool.reclaim_in(&relative).unwrap(), 1);
}

#[test]
fn physical_legacy_records_cannot_authorize_an_existing_directory() {
    let f = Fixture::new();
    let dest = f.dir.join("job");
    f.pool.allocate(&dest, &f.base).unwrap();
    let record = std::fs::read_dir(f.pool.root().join("allocated"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let mut json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
    json["schema_version"] = 1.into();
    json.as_object_mut().unwrap().remove("directory");
    std::fs::write(dest.join("file"), "private").unwrap();
    for path in [relative_to_cwd(&dest), dest.clone()] {
        json["dest_path"] = serde_json::to_value(path).unwrap();
        let bytes = serde_json::to_vec(&json).unwrap();
        std::fs::write(&record, &bytes).unwrap();
        assert!(f.pool.adopt(&dest).is_err());
        assert!(f.pool.discard(&dest).is_err());
        assert!(f.pool.reclaim_in(&f.dir).is_err());
        assert_eq!(std::fs::read(&record).unwrap(), bytes);
        assert_eq!(
            std::fs::read_to_string(dest.join("file")).unwrap(),
            "private"
        );
    }
    std::fs::remove_dir_all(&dest).unwrap();
    f.pool.discard(&dest).unwrap();
    assert!(!record.exists());
}
