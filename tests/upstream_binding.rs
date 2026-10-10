mod common;
use clone_pool::{AllocatedClone, Pool, RepoPool, Sha};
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
    let template = f.pool.template_path();
    let refs = git(&template, &["show-ref"]);
    let origin = git(&template, &["config", "--get", "remote.origin.url"]);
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
    assert_eq!(git(&template, &["show-ref"]), refs);
    assert_eq!(
        git(&template, &["config", "--get", "remote.origin.url"]),
        origin
    );
    assert!(!template.join(".git/FETCH_HEAD").exists());
    git(&template, &["branch", "local-only"]);
    assert!(bound.resolve("local-only").is_err());
}

#[test]
fn binding_read_worktrees_are_isolated() {
    let f = Fixture::new();
    let local = f.pool.tip_worktree("main").unwrap();
    let remote = f.bound().tip_worktree("main").unwrap();
    assert_ne!(local, remote);
    assert_eq!(
        std::fs::read_to_string(local.join("value")).unwrap(),
        "local"
    );
    assert_eq!(
        std::fs::read_to_string(remote.join("value")).unwrap(),
        "remote"
    );
    assert_eq!(f.bound().tip_worktree("main").unwrap(), remote);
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
fn binding_fetch_from_template_stages_remote_history_without_changing_refs() {
    let f = Fixture::new();
    let clone = f
        .bound()
        .allocate(&f.tmp.path().join("allocated"), "main")
        .unwrap();
    let refs = git(clone.path(), &["show-ref"]);
    std::fs::write(f.work.join("value"), "next").unwrap();
    let next = add_and_commit(&f.work, "next");
    git(&f.work, &["push", f.remote.to_str().unwrap(), "main"]);
    clone.fetch_from_template().unwrap();
    assert!(clone.has_commit(&next).unwrap());
    assert_eq!(git(clone.path(), &["show-ref"]), refs);
    clone.release().unwrap();
}

#[test]
fn binding_resolves_unstaged_abbreviated_history_and_isolates_branch_paths() {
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
    let slash = bound.tip_worktree("topic/a").unwrap();
    let dash = bound.tip_worktree("topic-a").unwrap();
    assert_ne!(slash, dash);
    assert_eq!(git(&slash, &["rev-parse", "HEAD"]), later);
    assert_eq!(git(&dash, &["rev-parse", "HEAD"]), f.remote_tip.as_str());
    assert_eq!(
        RepoPool::open(bound.root())
            .with_upstream(f.remote.to_string_lossy())
            .tip_worktree("topic/a")
            .unwrap(),
        slash
    );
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
fn binding_resolves_abbreviated_ancestor_beyond_shallow_template_boundary() {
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
            &repo.template_path(),
            &["rev-parse", "--is-shallow-repository"]
        ),
        "true"
    );
    let refs = git(&repo.template_path(), &["show-ref"]);
    let bound = repo.clone().with_upstream(source_url);
    assert_eq!(bound.resolve(&ancestor[..12]).unwrap().as_str(), ancestor);
    let clone = bound
        .allocate(&tmp.path().join("allocated"), &ancestor)
        .unwrap();
    assert_eq!(clone.head().unwrap().as_str(), ancestor);
    assert_eq!(git(&repo.template_path(), &["show-ref"]), refs);
    assert!(!repo.template_path().join(".git/FETCH_HEAD").exists());
    clone.release().unwrap();
}

#[test]
fn binding_rejects_hex_named_refs_present_only_in_shared_template() {
    let f = Fixture::new();
    let template = f.pool.template_path();
    let bound = f.bound();
    git(&template, &["branch", "deadbeef"]);
    git(&template, &["tag", "cafebabe"]);
    for name in ["deadbeef", "cafebabe"] {
        assert!(
            bound.resolve(name).is_err(),
            "resolved template-only {name}"
        );
        assert!(
            bound.ensure_branch(name).is_err(),
            "ensured template-only {name}"
        );
        assert!(
            bound.tip_worktree(name).is_err(),
            "read template-only {name}"
        );
        assert!(
            bound.allocate(&f.tmp.path().join(name), name).is_err(),
            "allocated template-only {name}"
        );
    }
    // A hex-looking name actually advertised by the selected source still
    // has ref precedence, regardless of a conflicting shared-template ref.
    git(
        &f.work,
        &["push", f.remote.to_str().unwrap(), "main:deadbeef"],
    );
    assert_eq!(bound.resolve("deadbeef").unwrap(), f.remote_tip);
}

#[test]
fn binding_object_prefix_cannot_be_shadowed_by_shared_template_ref() {
    let f = Fixture::new();
    let bound = f.bound();
    let template = f.pool.template_path();
    let prefix = &f.remote_tip.as_str()[..12];
    git(&template, &["branch", prefix]);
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
