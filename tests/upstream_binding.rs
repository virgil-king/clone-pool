mod common;
use clone_pool::{AllocatedClone, CloneError, Pool, RepoPool, Sha};
use common::{add_and_commit, git};
use std::path::PathBuf;
use tempfile::TempDir;

struct Fixture {
    tmp: TempDir,
    local: PathBuf,
    remote: PathBuf,
    work: PathBuf,
    pool: RepoPool,
    local_tip: Sha,
    remote_tip: Sha,
}
impl Fixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let work = tmp.path().join("work");
        git(tmp.path(), &["init", "-b", "main", work.to_str().unwrap()]);
        std::fs::write(work.join("value"), "base").unwrap();
        add_and_commit(&work, "base");
        let local = tmp.path().join("local.git");
        let remote = tmp.path().join("remote.git");
        for path in [&local, &remote] {
            git(
                tmp.path(),
                &[
                    "clone",
                    "--bare",
                    work.to_str().unwrap(),
                    path.to_str().unwrap(),
                ],
            );
        }
        let pool = Pool::open(tmp.path().join("pool")).repo("repo");
        pool.init(local.to_str().unwrap(), None).unwrap();
        std::fs::write(work.join("value"), "local").unwrap();
        let local_tip = Sha::new(add_and_commit(&work, "local"));
        git(&work, &["push", local.to_str().unwrap(), "main"]);
        git(&work, &["reset", "--hard", "HEAD~1"]);
        std::fs::write(work.join("value"), "remote").unwrap();
        let remote_tip = Sha::new(add_and_commit(&work, "remote"));
        git(
            &work,
            &["push", remote.to_str().unwrap(), "main", "main:remote-only"],
        );
        Self {
            tmp,
            local,
            remote,
            work,
            pool,
            local_tip,
            remote_tip,
        }
    }
    fn bound(&self) -> RepoPool {
        self.pool
            .clone()
            .with_upstream(self.remote.to_string_lossy().into_owned())
    }
}

#[test]
fn binding_reads_divergent_sources_without_mutating_shared_refs() {
    let f = Fixture::new();
    let bound = f.bound();
    let mirror = f.pool.source_path();
    let refs = git(&mirror, &["show-ref"]);
    let origin = git(&mirror, &["config", "--get", "remote.origin.url"]);
    assert_eq!(bound.root(), f.pool.root());
    assert_eq!(
        bound.upstream_tip("main").unwrap(),
        Some(f.remote_tip.clone())
    );
    assert_eq!(
        f.pool.upstream_tip("main").unwrap(),
        Some(f.local_tip.clone())
    );
    assert_eq!(bound.resolve("main").unwrap(), f.remote_tip);
    assert_eq!(bound.ensure_branch("remote-only").unwrap(), f.remote_tip);
    assert_eq!(
        bound.resolve(&f.remote_tip.as_str()[..12]).unwrap(),
        f.remote_tip
    );
    assert_eq!(git(&mirror, &["show-ref"]), refs);
    assert_eq!(
        git(&mirror, &["config", "--get", "remote.origin.url"]),
        origin
    );
    assert!(!mirror.join("FETCH_HEAD").exists());
    git(&mirror, &["branch", "local-only"]);
    assert!(bound.resolve("local-only").is_err());
}

#[test]
fn binding_survives_serde_allocation_reuse_and_retained_fallback() {
    let f = Fixture::new();
    let legacy = serde_json::to_string(&f.pool).unwrap();
    assert_eq!(serde_json::from_str::<RepoPool>(&legacy).unwrap(), f.pool);
    assert_eq!(
        serde_json::from_str::<String>(&legacy).unwrap(),
        f.pool.root().to_str().unwrap()
    );
    let bound: RepoPool =
        serde_json::from_str(&serde_json::to_string(&f.bound()).unwrap()).unwrap();
    let clone = bound
        .allocate(&f.tmp.path().join("allocated"), "remote-only")
        .unwrap();
    assert_eq!(clone.head().unwrap(), f.remote_tip);
    let clone: AllocatedClone =
        serde_json::from_str(&serde_json::to_string(&clone).unwrap()).unwrap();
    std::fs::write(f.work.join("value"), "remote-new").unwrap();
    let next = Sha::new(add_and_commit(&f.work, "remote new"));
    git(&f.work, &["push", f.remote.to_str().unwrap(), "main"]);
    clone.reuse_at("main").unwrap();
    assert_eq!(clone.head().unwrap(), next);
    assert_eq!(clone.resolve("HEAD").unwrap(), next);
    std::fs::write(clone.path().join("artifact"), "retained").unwrap();
    let artifact = Sha::new(add_and_commit(clone.path(), "artifact"));
    bound
        .retain_commits(&clone, "test", std::slice::from_ref(&artifact))
        .unwrap();
    clone.release().unwrap();
    let recycled = bound
        .allocate(&f.tmp.path().join("recycled"), &artifact)
        .unwrap();
    assert_eq!(recycled.head().unwrap(), artifact);
    recycled.reuse_at(&artifact).unwrap();
    recycled.release().unwrap();
    let remote = bound.allocate(&f.tmp.path().join("again"), "main").unwrap();
    assert_eq!(remote.head().unwrap(), next);
    remote.release().unwrap();
}

#[test]
fn binding_retained_preflight_and_implicit_writes_use_selected_source() {
    let f = Fixture::new();
    let bound = f.bound();
    let clone = bound
        .allocate(&f.tmp.path().join("artifact"), "main")
        .unwrap();
    std::fs::write(clone.path().join("artifact"), "retained").unwrap();
    let artifact = Sha::new(add_and_commit(clone.path(), "artifact"));
    bound
        .retain_commits(&clone, "test", std::slice::from_ref(&artifact))
        .unwrap();
    clone.release().unwrap();
    let preflight = bound.preflight_push_retained(&artifact, "main").unwrap();
    assert_eq!(preflight.target_at, Some(f.remote_tip.clone()));
    assert_eq!(preflight.fast_forward_ok, Some(true));
    let outcome = bound
        .push_retained_to_upstream(&artifact, "main", &f.remote_tip)
        .unwrap();
    assert!(matches!(outcome, clone_pool::PushOutcome::Pushed { .. }));
    bound.ensure_upstream_branch("topic", "main").unwrap();
    assert_eq!(bound.upstream_tip("topic").unwrap(), Some(artifact));
    assert_eq!(f.pool.upstream_tip("topic").unwrap(), None);
    assert_eq!(git(&f.local, &["rev-parse", "main"]), f.local_tip.as_str());
}

#[test]
fn binding_resolves_unstaged_abbreviated_history_and_similar_branch_names() {
    let f = Fixture::new();
    std::fs::write(f.work.join("value"), "later").unwrap();
    let later = add_and_commit(&f.work, "later");
    git(
        &f.work,
        &["push", f.remote.to_str().unwrap(), "main", "main:topic/a"],
    );
    git(
        &f.work,
        &[
            "push",
            f.remote.to_str().unwrap(),
            &format!("{}:refs/heads/topic-a", f.remote_tip),
        ],
    );
    let bound = f.bound();
    assert_eq!(
        bound.resolve(&f.remote_tip.as_str()[..12]).unwrap(),
        f.remote_tip
    );
    // Branch names that differ only in `/` and `-` resolve apart.
    assert_eq!(bound.resolve("topic/a").unwrap().as_str(), later);
    assert_eq!(bound.resolve("topic-a").unwrap(), f.remote_tip);
}

#[test]
fn binding_clone_resolve_keeps_local_refs_and_fetches_missing_upstream_refs() {
    let f = Fixture::new();
    let clone = f
        .bound()
        .allocate(&f.tmp.path().join("allocated"), "main")
        .unwrap();
    git(clone.path(), &["branch", "candidate"]);
    assert_eq!(clone.resolve("candidate").unwrap(), f.remote_tip);
    std::fs::write(f.work.join("value"), "next").unwrap();
    let next = Sha::new(add_and_commit(&f.work, "next"));
    git(
        &f.work,
        &["push", f.remote.to_str().unwrap(), "main:new-remote-only"],
    );
    assert_eq!(clone.resolve("new-remote-only").unwrap(), next);
    clone.release().unwrap();
}

#[test]
fn binding_resolves_an_abbreviated_ancestor_without_touching_refs() {
    let tmp = tempfile::tempdir().unwrap();
    let source = tmp.path().join("source");
    git(
        tmp.path(),
        &["init", "-b", "main", source.to_str().unwrap()],
    );
    std::fs::write(source.join("value"), "ancestor").unwrap();
    let ancestor = add_and_commit(&source, "ancestor");
    std::fs::write(source.join("value"), "bootstrap tip").unwrap();
    add_and_commit(&source, "tip");
    let source_url = format!("file://{}", source.display());
    let repo = Pool::open(tmp.path().join("pool")).repo("repo");
    repo.init(&source_url, None).unwrap();
    assert_eq!(
        git(
            &repo.source_path(),
            &["rev-parse", "--is-shallow-repository"]
        ),
        "false",
        "the mirror holds full history"
    );
    let refs = git(&repo.source_path(), &["show-ref"]);
    let bound = repo.clone().with_upstream(source_url);
    assert_eq!(bound.resolve(&ancestor[..12]).unwrap().as_str(), ancestor);
    let clone = bound
        .allocate(&tmp.path().join("allocated"), &ancestor)
        .unwrap();
    assert_eq!(clone.head().unwrap().as_str(), ancestor);
    assert_eq!(git(&repo.source_path(), &["show-ref"]), refs);
    assert!(!repo.source_path().join("FETCH_HEAD").exists());
    clone.release().unwrap();
}

#[test]
fn binding_rejects_hex_named_refs_present_only_in_shared_mirror() {
    let f = Fixture::new();
    let mirror = f.pool.source_path();
    let bound = f.bound();
    git(&mirror, &["branch", "deadbeef"]);
    git(&mirror, &["tag", "cafebabe"]);
    for name in ["deadbeef", "cafebabe"] {
        assert!(bound.resolve(name).is_err(), "resolved mirror-only {name}");
        assert!(
            bound.ensure_branch(name).is_err(),
            "ensured mirror-only {name}"
        );
        assert!(
            bound.allocate(&f.tmp.path().join(name), name).is_err(),
            "allocated mirror-only {name}"
        );
    }
    // A hex-looking name actually advertised by the selected source still
    // has ref precedence, regardless of a conflicting shared mirror ref.
    git(
        &f.work,
        &["push", f.remote.to_str().unwrap(), "main:deadbeef"],
    );
    assert_eq!(bound.resolve("deadbeef").unwrap(), f.remote_tip);
}

#[test]
fn binding_object_prefix_cannot_be_shadowed_by_shared_mirror_ref() {
    let f = Fixture::new();
    let bound = f.bound();
    let mirror = f.pool.source_path();
    let prefix = &f.remote_tip.as_str()[..12];
    git(&mirror, &["branch", prefix]);
    // The object starts only in the bound source, then remains available
    // locally on the second call. Neither path may consult the local label.
    assert_eq!(bound.resolve(prefix).unwrap(), f.remote_tip);
    assert_eq!(bound.resolve(prefix).unwrap(), f.remote_tip);
    let clone = bound
        .allocate(&f.tmp.path().join("prefix"), prefix)
        .unwrap();
    assert_eq!(clone.head().unwrap(), f.remote_tip);
    clone.release().unwrap();
}

/// A bound clone reuses at a commit it already holds, or one the mirror
/// holds, without asking its source: a commit made in the clone and never
/// retained, and a retained one while the source is unreachable.
#[test]
fn binding_reuse_at_a_held_commit_needs_no_source() {
    let f = Fixture::new();
    let bound = f.bound();
    let clone = bound
        .allocate(&f.tmp.path().join("allocated"), "main")
        .unwrap();
    std::fs::write(clone.path().join("local"), "only here").unwrap();
    let local = add_and_commit(clone.path(), "local only");
    std::fs::write(clone.path().join("local"), "and on").unwrap();
    add_and_commit(clone.path(), "later");
    clone.reuse_at(&local).unwrap();
    assert_eq!(clone.head().unwrap().as_str(), local);

    std::fs::write(clone.path().join("kept"), "retained").unwrap();
    let kept = Sha::new(add_and_commit(clone.path(), "retained"));
    bound
        .retain_commits(&clone, "test", std::slice::from_ref(&kept))
        .unwrap();
    clone.reuse_at(f.remote_tip.as_str()).unwrap();
    std::fs::rename(&f.remote, f.tmp.path().join("remote-gone.git")).unwrap();
    clone.reuse_at(&kept).unwrap();
    assert_eq!(clone.head().unwrap(), kept);
    clone.release().unwrap();
}

/// `record_merged` on a bound handle fetches a merge commit it lacks from the
/// bound source, where a merge made after a bound push lives.
#[test]
fn binding_record_merged_fetches_from_the_bound_source() {
    let f = Fixture::new();
    std::fs::write(f.work.join("value"), "merged on the source").unwrap();
    let merged = Sha::new(add_and_commit(&f.work, "merge made by the source"));
    git(&f.work, &["push", f.remote.to_str().unwrap(), "main"]);
    f.bound().record_merged(&merged).unwrap();
    let ledger = format!("refs/retained/merged/{}", merged.as_str());
    assert_eq!(
        git(&f.pool.source_path(), &["rev-parse", &ledger]),
        merged.as_str()
    );
}

/// A branch whose name has the shape of a full object id of another hash
/// length (64 hex digits in a SHA-1 repository) is still a branch: a bound
/// handle asks its source for it, and never takes the mirror's branch of that
/// name for an object id.
#[test]
fn binding_never_mistakes_an_id_shaped_branch_for_an_object() {
    let f = Fixture::new();
    let name = "a".repeat(64);
    git(
        &f.work,
        &[
            "push",
            f.local.to_str().unwrap(),
            &format!("{}:refs/heads/{name}", f.local_tip),
        ],
    );
    git(
        &f.work,
        &[
            "push",
            f.remote.to_str().unwrap(),
            &format!("{}:refs/heads/{name}", f.remote_tip),
        ],
    );
    // The mirror learns the local source's branch of that name.
    assert_eq!(f.pool.ensure_branch(&name).unwrap(), f.local_tip);

    let bound = f.bound();
    assert_eq!(bound.resolve(&name).unwrap(), f.remote_tip);
    let clone = bound
        .allocate(&f.tmp.path().join("allocated"), &name)
        .unwrap();
    assert_eq!(
        clone.head().unwrap(),
        f.remote_tip,
        "allocate asked the bound source"
    );
    clone.reuse_at(f.local_tip.as_str()).unwrap();
    clone.reuse_at(&name).unwrap();
    assert_eq!(
        clone.head().unwrap(),
        f.remote_tip,
        "reuse_at asked the bound source"
    );
    clone.release().unwrap();
}

/// Object ids are case-insensitive: an uppercase full id of a retained commit
/// is served from the pool without its source, for allocation and reuse.
#[test]
fn binding_serves_a_held_commit_named_in_uppercase_without_its_source() {
    let f = Fixture::new();
    let bound = f.bound();
    let clone = bound
        .allocate(&f.tmp.path().join("allocated"), "main")
        .unwrap();
    std::fs::write(clone.path().join("kept"), "retained").unwrap();
    let kept = Sha::new(add_and_commit(clone.path(), "retained"));
    bound
        .retain_commits(&clone, "test", std::slice::from_ref(&kept))
        .unwrap();
    clone.reuse_at(f.remote_tip.as_str()).unwrap();
    std::fs::rename(&f.remote, f.tmp.path().join("remote-gone.git")).unwrap();
    let upper = kept.as_str().to_uppercase();

    clone.reuse_at(&upper).unwrap();
    assert_eq!(clone.head().unwrap(), kept, "reuse_at");
    clone.release().unwrap();
    let recycled = bound
        .allocate(&f.tmp.path().join("recycled"), &upper)
        .unwrap();
    assert_eq!(recycled.head().unwrap(), kept, "recycled-slot allocation");
    let fresh = bound.allocate(&f.tmp.path().join("fresh"), &upper).unwrap();
    assert_eq!(fresh.head().unwrap(), kept, "fresh allocation");
    recycled.release().unwrap();
    fresh.release().unwrap();
}

#[test]
fn allocation_pins_prefix_even_when_a_recycled_branch_shadows_it() {
    for bound in [false, true] {
        let f = Fixture::new();
        let (repo, tip) = if bound {
            (f.bound(), &f.remote_tip)
        } else {
            (f.pool.clone(), &f.local_tip)
        };
        let prefix = &tip.as_str()[..12];
        let dest = f.tmp.path().join("slot");
        let first = repo.allocate(&dest, "main").unwrap();
        assert_eq!(&first.head().unwrap(), tip);
        let parent = git(&dest, &["rev-parse", "HEAD^"]);
        git(&dest, &["branch", prefix, &parent]);
        first.reuse_at(prefix).unwrap();
        assert_eq!(
            first.head().unwrap().as_str(),
            if bound { tip.as_str() } else { &parent }
        );
        first.release().unwrap();

        let recycled = repo.allocate(&dest, prefix).unwrap();
        let fresh = repo.allocate(&f.tmp.path().join("fresh"), prefix).unwrap();
        assert_eq!(&fresh.head().unwrap(), tip);
        assert_eq!(recycled.head().unwrap(), fresh.head().unwrap());
    }
}

#[test]
fn allocation_distinguishes_missing_names_from_unreachable_sources() {
    for bound in [false, true] {
        let f = Fixture::new();
        let (pool, source) = if bound {
            (f.bound(), &f.remote)
        } else {
            (f.pool.clone(), &f.local)
        };
        let dest = f.tmp.path().join("slot");
        let seed = pool.allocate(&dest, "main").unwrap();
        let second = f.tmp.path().join("second");
        let check = |name: &str, retryable: bool| {
            let err = pool.allocate(&second, name).unwrap_err();
            assert_eq!(err.is_retryable(), retryable, "{err:?}");
            assert_eq!(
                matches!(err, CloneError::UnresolvableRef { .. }),
                !retryable
            );
        };
        check("absent", false);
        let offline = f.tmp.path().join("offline");
        std::fs::rename(source, &offline).unwrap();
        check("main", true);
        seed.release().unwrap();
        check("main", true);
        std::fs::rename(&offline, source).unwrap();
        check("absent", false);
        assert_eq!(pool.recycled_slot_count().unwrap(), 1);
        git(&f.work, &["fetch", source.to_str().unwrap(), "main"]);
        git(&f.work, &["reset", "--hard", "FETCH_HEAD"]);
        let tip = common::git_commit(&f.work, "advance");
        git(&f.work, &["push", source.to_str().unwrap(), "main"]);
        let recycled = pool.allocate(&dest, "main").unwrap();
        let fresh = pool.allocate(&second, "main").unwrap();
        assert_eq!(recycled.head().unwrap().as_str(), tip);
        assert_eq!(fresh.head().unwrap(), recycled.head().unwrap());
    }
}
