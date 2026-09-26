//! Concurrent randomized stress ("fuzz") test for `clone-pool`.
//!
//! Many worker threads run weighted-random sequences of pool operations
//! against a shared pool, each thread owning its own clones. After every
//! op a worker re-verifies the local invariants on the clones it holds
//! ("clone at SHA X still exists, is clean, contains the anchor"). When
//! all workers finish and the pool is quiescent, the main thread checks
//! global invariants that only hold without concurrent mutation
//! (slot-count conservation, bare repos resolve every SHA, the
//! clean/allocate/release count oracle).
//!
//! Why a hand-rolled seeded stress harness rather than `cargo-fuzz`,
//! `proptest`, `loom`, or `shuttle`:
//!   * the unit under test drives `git` subprocesses and an inter-process
//!     `flock`, so byte-input fuzzers (cargo-fuzz) and in-process
//!     interleaving explorers (loom/shuttle, which need instrumented sync
//!     primitives) cannot model it;
//!   * a seeded PRNG keeps the *operation choices* reproducible (print the
//!     seed, re-run with `CLONE_POOL_FUZZ_SEED`); thread *timing* still
//!     varies, which is the point — that is where the race coverage lives.
//!
//! The companion `fuzz_sequential` test provides the precise,
//! exact-oracle, shrinkable layer this one trades away for concurrency.
//!
//! Tunables (env): `CLONE_POOL_FUZZ_SEED` (int or `random`),
//! `CLONE_POOL_FUZZ_THREADS`, `CLONE_POOL_FUZZ_ITERS` (per worker).
//!
//! Public-API coverage map (op = exercised as a random op, ver = used in
//! a verification):
//!   Pool::{open(ver/setup), root(ver), repo(op), repos(ver),
//!          clean_all(ver)}
//!   RepoPool::{open(ver), root(ver), name(ver), source_path(ver),
//!          is_initialized(ver), init(setup), ensure_branch(op/setup),
//!          resolve(op+ver), tip_worktree(op+ver), allocate(op),
//!          adopt(op), retain_commits(op), drop_retained(teardown),
//!          stage_retained_commit(op), retain_has_commit(op),
//!          preflight_push_retained(op), push_retained_to_upstream(op),
//!          push_retained_branch_to_remote(op), reclaim_orphans_in(op),
//!          clean(op), recycled_slot_count(op+ver)}
//!   AllocatedClone::{path(op), has_uncommitted_changes(op), is_clean(op),
//!          discard_changes(op), has_commit(op+ver), reset_to(op),
//!          reuse_at(op), head(op+ver), resolve(op), fetch_from_template(op),
//!          fetch(op), stage_retained_commit(op), status(op), release(op)}
//!   Sha::{new, as_str, into_string, Display, From, AsRef} (op)
//!   Status fields (op), CloneError::{is_retryable, Display} (op),
//!   PreflightResult / PushOutcome / RemotePushOutcome (op)

mod common;

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use clone_pool::{AllocatedClone, CloneError, Pool, PushOutcome, RemotePushOutcome, Sha};

use common::{env_seed, env_usize, git, Harness, Rng, FEATURE_BRANCHES, MERGE_TARGET, REPO_NAMES};

const DEFAULT_SEED: u64 = 0x5EED_C0FF_EE15_600D;
const MAX_HELD: usize = 4;
/// Retain namespace shared by all workers. Commits authored mid-run are
/// retained here so any worker can later *allocate* at them (exercising
/// `allocate`'s retain-repo fallback). Never dropped until teardown, so
/// the objects stay reachable for the whole run.
const SHARED_NS: &str = "shared";

/// Clone-able view of the fixture shared across worker threads (the
/// `Harness` itself owns a `TempDir` and stays on the main thread).
struct Shared {
    pool_dir: PathBuf,
    upstream: String,
    fork: String,
    work_dir: PathBuf,
    shas: Vec<Sha>,
    /// Per-repo count of successful allocations (index parallels `REPO_NAMES`).
    alloc_counts: Vec<AtomicUsize>,
    /// Per-repo registry of SHAs authored + retained during the run, so a
    /// worker can allocate at a commit that did not exist at setup time.
    retained: Vec<Mutex<Vec<Sha>>>,
    /// Monotonic counter making every allocation destination unique.
    dest_counter: AtomicUsize,
}

impl Shared {
    fn anchor(&self) -> &Sha {
        &self.shas[0]
    }
    fn next_dest(&self) -> PathBuf {
        let n = self.dest_counter.fetch_add(1, Ordering::Relaxed);
        self.work_dir.join(format!("c{n}"))
    }
}

/// One clone a worker currently holds, with the SHA we expect its HEAD at.
struct Held {
    clone: AllocatedClone,
    sha: Sha,
    /// Index into `REPO_NAMES` of the owning repo.
    repo_idx: usize,
}

#[test]
fn concurrent_fuzz() {
    let seed = env_seed(DEFAULT_SEED);
    let threads = env_usize(
        "CLONE_POOL_FUZZ_THREADS",
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(2, 8),
    );
    let iters = env_usize("CLONE_POOL_FUZZ_ITERS", 50);
    eprintln!(
        "concurrent_fuzz: seed={seed} threads={threads} iters/worker={iters} \
         (reproduce with CLONE_POOL_FUZZ_SEED={seed})"
    );

    let harness = Harness::setup(seed);
    let shared = Arc::new(Shared {
        pool_dir: harness.pool_dir.clone(),
        upstream: harness.upstream_str().to_string(),
        fork: harness.fork_str().to_string(),
        work_dir: harness.work_dir.clone(),
        shas: harness.shas.clone(),
        alloc_counts: REPO_NAMES.iter().map(|_| AtomicUsize::new(0)).collect(),
        retained: REPO_NAMES.iter().map(|_| Mutex::new(Vec::new())).collect(),
        dest_counter: AtomicUsize::new(0),
    });

    let mut root_rng = Rng::new(seed);
    let handles: Vec<_> = (0..threads)
        .map(|w| {
            let shared = Arc::clone(&shared);
            let worker_seed = root_rng.split(w as u64 + 1);
            std::thread::spawn(move || worker(w, worker_seed, iters, shared))
        })
        .collect();
    for h in handles {
        h.join().expect("worker thread panicked");
    }

    terminal_verification(&harness, &shared);
    eprintln!("concurrent_fuzz: all invariants held (seed={seed})");
}

fn worker(worker_id: usize, seed: u64, iters: usize, shared: Arc<Shared>) {
    let mut rng = Rng::new(seed);
    let pool = Pool::open(&shared.pool_dir);
    let mut held: Vec<Held> = Vec::new();
    let mut pr_seq: usize = 0;

    // Weighted op menu. Allocation is favored when empty; the rest churn
    // the lifecycle and exercise the read/retain/push surface.
    // Indices: 0 alloc, 1 release, 2 reset_to, 3 reuse_at, 4 dirty/discard,
    //          5 commit+retain+push, 6 reads/misc, 7 clean, 8 reclaim,
    //          9 tip_worktree, 10 ensure_branch.
    const WEIGHTS: [u32; 11] = [10, 7, 6, 6, 5, 5, 8, 2, 2, 2, 3];

    for _ in 0..iters {
        let repo_idx = rng.below(REPO_NAMES.len());
        let repo = pool.repo(REPO_NAMES[repo_idx]);

        let mut op = rng.weighted(&WEIGHTS);
        // Repair impossible choices given current holdings.
        if held.len() >= MAX_HELD && op == 0 {
            op = 1; // full: release instead of allocate
        }
        if held.is_empty() && matches!(op, 1..=6) {
            op = 0; // empty: must allocate before clone-scoped ops
        }

        match op {
            0 => {
                // allocate. Usually at a fixed branch tip; sometimes at a
                // SHA authored + retained earlier in *this* run, exercising
                // allocate's retain-repo fallback for a commit absent from
                // the template.
                let sha = {
                    let mut chosen = None;
                    if rng.chance(1, 3) {
                        let reg = shared.retained[repo_idx].lock().unwrap();
                        if !reg.is_empty() {
                            chosen = Some(reg[rng.below(reg.len())].clone());
                        }
                    }
                    chosen.unwrap_or_else(|| shared.shas[rng.below(shared.shas.len())].clone())
                };
                let dest = shared.next_dest();
                let clone = repo
                    .allocate(&dest, &sha)
                    .unwrap_or_else(|e| panic!("allocate({sha}) failed: {}", classify(&e)));
                assert_eq!(clone.path(), dest, "allocate honored dest path");
                assert_eq!(clone.head().unwrap(), sha, "fresh clone HEAD == requested");
                assert!(clone.is_clean().unwrap(), "fresh clone is clean");
                assert!(clone.has_commit(&sha).unwrap(), "clone contains its base");
                assert!(
                    clone.has_commit(shared.anchor()).unwrap(),
                    "clone contains anchor"
                );
                shared.alloc_counts[repo_idx].fetch_add(1, Ordering::Relaxed);
                held.push(Held {
                    clone,
                    sha,
                    repo_idx,
                });
            }
            1 => {
                // release
                let i = rng.below(held.len());
                let h = held.swap_remove(i);
                let path = h.clone.path().to_path_buf();
                // Released clone is clean by our invariant; release must succeed.
                h.clone
                    .release()
                    .unwrap_or_else(|e| panic!("release failed: {}", classify(&e)));
                assert!(!path.exists(), "released dest path is gone");
            }
            2 => {
                // reset_to (lock-free; targets a SHA already in the clone)
                let i = rng.below(held.len());
                let target = shared.shas[rng.below(shared.shas.len())].clone();
                held[i]
                    .clone
                    .reset_to(&target)
                    .unwrap_or_else(|e| panic!("reset_to({target}) failed: {}", classify(&e)));
                assert_eq!(held[i].clone.head().unwrap(), target);
                assert!(held[i].clone.is_clean().unwrap());
                held[i].sha = target;
            }
            3 => {
                // reuse_at (fetches if absent)
                let i = rng.below(held.len());
                let target = shared.shas[rng.below(shared.shas.len())].clone();
                held[i]
                    .clone
                    .reuse_at(&target)
                    .unwrap_or_else(|e| panic!("reuse_at({target}) failed: {}", classify(&e)));
                assert_eq!(held[i].clone.head().unwrap(), target);
                assert!(held[i].clone.is_clean().unwrap());
                held[i].sha = target;
            }
            4 => {
                // dirty the worktree, inspect Status, then discard
                let i = rng.below(held.len());
                let path = held[i].clone.path();
                std::fs::write(path.join("README"), "dirtied\n").unwrap();
                std::fs::write(path.join("scratch-untracked"), "u\n").unwrap();
                assert!(
                    held[i].clone.has_uncommitted_changes().unwrap(),
                    "dirty clone reports uncommitted changes"
                );
                assert!(!held[i].clone.is_clean().unwrap(), "dirty clone not clean");
                let st = held[i].clone.status().unwrap();
                assert!(!st.modified.is_empty(), "modified bucket populated");
                assert!(!st.untracked.is_empty(), "untracked bucket populated");
                held[i]
                    .clone
                    .discard_changes()
                    .unwrap_or_else(|e| panic!("discard_changes failed: {}", classify(&e)));
                assert!(held[i].clone.is_clean().unwrap(), "clean after discard");
                assert!(!held[i].clone.has_uncommitted_changes().unwrap());
                let st = held[i].clone.status().unwrap();
                assert!(
                    st.modified.is_empty()
                        && st.untracked.is_empty()
                        && st.staged.is_empty()
                        && st.deleted.is_empty(),
                    "empty Status after discard"
                );
                assert_eq!(held[i].clone.head().unwrap(), held[i].sha, "HEAD unchanged");
            }
            5 => {
                // commit a new artifact, retain it, then exercise the
                // preflight/push family. Clone-scoped, so use the *owner*
                // repo (the one this clone was allocated from).
                let i = rng.below(held.len());
                let owner_idx = held[i].repo_idx;
                let owner = pool.repo(REPO_NAMES[owner_idx]);
                let path = held[i].clone.path().to_path_buf();
                let n = shared.dest_counter.fetch_add(1, Ordering::Relaxed);
                std::fs::write(path.join(format!("artifact-{worker_id}-{n}")), "x\n").unwrap();
                common::add_and_commit(&path, &format!("artifact {worker_id}/{n}"));
                let newsha = held[i].clone.head().unwrap();
                assert!(held[i].clone.is_clean().unwrap(), "clean after commit");
                assert!(held[i].clone.has_commit(&newsha).unwrap());
                assert!(held[i].clone.has_commit(shared.anchor()).unwrap());
                let prev = held[i].sha.clone();
                assert!(
                    held[i].clone.has_commit(&prev).unwrap(),
                    "new commit descends from previous HEAD"
                );
                held[i].sha = newsha.clone();

                // retain + reachability checks
                owner
                    .retain_commits(&held[i].clone, SHARED_NS, std::slice::from_ref(&newsha))
                    .unwrap_or_else(|e| panic!("retain_commits failed: {}", classify(&e)));
                assert!(
                    owner.retain_has_commit(&newsha).unwrap(),
                    "retain repo holds the retained sha"
                );
                assert!(
                    held[i].clone.stage_retained_commit(&newsha).unwrap(),
                    "AllocatedClone::stage_retained_commit reaches retained sha"
                );
                assert!(
                    owner
                        .stage_retained_commit(&held[i].clone, &newsha)
                        .unwrap(),
                    "RepoPool::stage_retained_commit reaches retained sha"
                );
                // Publish for other workers to allocate at (retain-fallback).
                shared.retained[owner_idx]
                    .lock()
                    .unwrap()
                    .push(newsha.clone());

                // FF-merge push onto the shared target (CAS under contention)
                let pf = owner
                    .preflight_push_retained(&newsha, MERGE_TARGET)
                    .unwrap_or_else(|e| panic!("preflight failed: {}", classify(&e)));
                if pf.already_at_tip {
                    assert_eq!(
                        pf.fast_forward_ok,
                        Some(true),
                        "already-at-tip implies FF-ok"
                    );
                }
                if let Some(target_at) = pf.target_at.clone() {
                    let outcome = owner
                        .push_retained_to_upstream(&newsha, MERGE_TARGET, &target_at)
                        .unwrap_or_else(|e| {
                            panic!("push_retained_to_upstream errored: {}", classify(&e))
                        });
                    assert_upstream_outcome(&outcome);
                }

                // per-PR-head ref push to the fork: usually a unique branch,
                // occasionally a shared one to provoke RefAlreadyExists.
                pr_seq += 1;
                let branch = if rng.chance(1, 5) {
                    "pr-shared".to_string()
                } else {
                    format!("pr-w{worker_id}-{pr_seq}")
                };
                let outcome = owner
                    .push_retained_branch_to_remote(&newsha, &shared.fork, &branch)
                    .unwrap_or_else(|e| {
                        panic!("push_retained_branch_to_remote errored: {}", classify(&e))
                    });
                assert_remote_outcome(&outcome);
            }
            6 => {
                // read-only surface + Sha value-type round-trips + an
                // intentional error to exercise CloneError.
                let i = rng.below(held.len());
                let h = &held[i];
                let owner = pool.repo(REPO_NAMES[h.repo_idx]);
                assert_eq!(h.clone.resolve("HEAD").unwrap(), h.sha);
                assert!(!h.clone.has_uncommitted_changes().unwrap());
                let st = h.clone.status().unwrap();
                assert!(st.modified.is_empty() && st.untracked.is_empty());

                // adopt reconstructs an equivalent handle (owner repo holds
                // this clone's allocation record).
                let re = owner
                    .adopt(h.clone.path())
                    .unwrap_or_else(|e| panic!("adopt failed: {}", classify(&e)));
                assert_eq!(re.path(), h.clone.path());

                // fetches against template and an arbitrary remote.
                h.clone
                    .fetch_from_template()
                    .unwrap_or_else(|e| panic!("fetch_from_template failed: {}", classify(&e)));
                let br = FEATURE_BRANCHES[rng.below(FEATURE_BRANCHES.len())];
                h.clone
                    .fetch(&shared.upstream, br)
                    .unwrap_or_else(|e| panic!("fetch({br}) failed: {}", classify(&e)));

                // RepoPool::resolve against a template-present SHA.
                let known = &shared.shas[rng.below(shared.shas.len())];
                assert_eq!(&repo.resolve(known).unwrap(), known);

                // Sha value-type API.
                let s = h.sha.clone();
                let raw = s.as_str().to_string();
                assert_eq!(Sha::from(raw.clone()).as_str(), raw);
                assert_eq!(Sha::from(raw.as_str()), s);
                assert_eq!(s.clone().into_string(), raw);
                assert_eq!(format!("{s}"), raw);
                let _as_ref: &str = s.as_ref();

                // CloneError: an unresolvable ref is terminal (not retryable).
                let err = repo
                    .resolve("definitely-not-a-real-ref-xyz")
                    .expect_err("bogus ref must not resolve");
                assert!(!err.is_retryable(), "UnresolvableRef is terminal: {err:?}");
                assert!(!err.to_string().is_empty(), "error has a Display message");
            }
            7 => {
                // clean recycled slots (lock-serialized; safe concurrently)
                repo.clean()
                    .unwrap_or_else(|e| panic!("clean failed: {}", classify(&e)));
                let _ = repo.recycled_slot_count().unwrap();
            }
            8 => {
                // reclaim_orphans_in: every allocation in this process is
                // owned by a live PID, so nothing is reclaimable.
                let n = repo
                    .reclaim_orphans_in(&shared.work_dir)
                    .unwrap_or_else(|e| panic!("reclaim_orphans_in failed: {}", classify(&e)));
                assert_eq!(n, 0, "no dead-PID orphans while this process is alive");
            }
            9 => {
                // tip_worktree is documented lock-free / race-safe.
                let wt = repo
                    .tip_worktree("main")
                    .unwrap_or_else(|e| panic!("tip_worktree failed: {}", classify(&e)));
                assert!(wt.exists(), "tip worktree path exists");
                let head = git(&wt, &["rev-parse", "HEAD"]);
                assert_eq!(head, shared.anchor().as_str(), "tip worktree at main tip");
            }
            10 => {
                // ensure_branch on an already-present branch: no fetch,
                // returns the known tip.
                let bi = rng.below(FEATURE_BRANCHES.len());
                let got = repo
                    .ensure_branch(FEATURE_BRANCHES[bi])
                    .unwrap_or_else(|e| panic!("ensure_branch failed: {}", classify(&e)));
                assert_eq!(got, shared.shas[bi + 1], "ensure_branch returns known tip");
            }
            _ => unreachable!(),
        }

        // ---- periodic (per-op) local verification of everything held ----
        for h in &held {
            assert!(h.clone.path().exists(), "held clone dir still exists");
            assert_eq!(
                h.clone.head().unwrap(),
                h.sha,
                "held clone still at its SHA"
            );
            assert!(h.clone.is_clean().unwrap(), "held clone still clean");
            assert!(h.clone.has_commit(&h.sha).unwrap());
            assert!(
                h.clone.has_commit(shared.anchor()).unwrap(),
                "held clone still contains anchor"
            );
        }
    }

    // ---- teardown: release everything this worker still holds, so the
    // pool is quiescent for the terminal global checks. The shared retain
    // namespace is dropped once, centrally, after all workers join. ----
    for h in held.drain(..) {
        // Ensure clean before release (defensive; our invariant already holds).
        let _ = h.clone.discard_changes();
        h.clone
            .release()
            .unwrap_or_else(|e| panic!("teardown release failed: {}", classify(&e)));
    }
}

/// All upstream-push outcomes are legitimate results of racing FF merges.
/// `OtherGitError` is tolerated because concurrent pushes to one bare ref
/// can lose the ref-lock race, which git reports as a generic error rather
/// than a clean non-FF rejection.
fn assert_upstream_outcome(outcome: &PushOutcome) {
    match outcome {
        PushOutcome::Pushed { .. }
        | PushOutcome::AlreadyAtTip { .. }
        | PushOutcome::LeaseStale { .. }
        | PushOutcome::NotFastForward { .. }
        | PushOutcome::TargetBranchMissing
        | PushOutcome::OtherGitError { .. } => {}
    }
}

fn assert_remote_outcome(outcome: &RemotePushOutcome) {
    match outcome {
        RemotePushOutcome::Pushed { .. }
        | RemotePushOutcome::AlreadyAtTarget { .. }
        | RemotePushOutcome::RefAlreadyExists { .. }
        | RemotePushOutcome::OtherGitError { .. } => {}
    }
}

fn classify(e: &CloneError) -> String {
    format!("{e} (retryable={})", e.is_retryable())
}

/// Global invariants checked once the pool is quiescent (all workers
/// joined, every clone released).
fn terminal_verification(harness: &Harness, shared: &Shared) {
    let pool = harness.pool();

    // Pool::root / repos() enumerates exactly the initialized repos.
    assert_eq!(pool.root(), harness.pool_dir.as_path());
    let mut names: Vec<String> = pool.repos().unwrap().iter().map(|r| r.name()).collect();
    names.sort();
    let mut expected: Vec<String> = REPO_NAMES.iter().map(|s| s.to_string()).collect();
    expected.sort();
    assert_eq!(names, expected, "Pool::repos lists the initialized repos");

    for (idx, name) in REPO_NAMES.iter().enumerate() {
        let repo = pool.repo(name);

        // RepoPool identity accessors.
        assert!(repo.is_initialized(), "{name} initialized");
        assert_eq!(repo.name(), *name);
        assert_eq!(repo.root(), harness.pool_dir.join(name).as_path());
        let tpl = repo.source_path();
        assert!(tpl.exists(), "{name} template exists");
        assert_eq!(git(&tpl, &["rev-parse", "--is-bare-repository"]), "true");

        // Bare/template repo resolves every allocatable SHA.
        for sha in &shared.shas {
            assert_eq!(&repo.resolve(sha).unwrap(), sha, "{name} resolves {sha}");
        }

        // Every SHA authored + retained during the run is reachable in the
        // retain repo; then drop_retained clears the shared namespace.
        let dynamic = shared.retained[idx].lock().unwrap().clone();
        for sha in &dynamic {
            assert!(
                repo.retain_has_commit(sha).unwrap(),
                "{name} retain repo holds dynamically-retained {sha}"
            );
        }
        repo.drop_retained(SHARED_NS).unwrap();

        // Slot-count conservation bound: at quiescence the recycled slot
        // count cannot exceed the number of allocations this repo served.
        let allocs = shared.alloc_counts[idx].load(Ordering::Relaxed);
        let recycled = repo.recycled_slot_count().unwrap();
        assert!(
            recycled <= allocs,
            "{name}: recycled slots {recycled} exceed allocations {allocs}"
        );

        // Deterministic count oracle: clean -> 0; one round-trip -> 1.
        repo.clean().unwrap();
        assert_eq!(repo.recycled_slot_count().unwrap(), 0, "{name} clean -> 0");
        let dest = shared.work_dir.join(format!("terminal-{name}"));
        let clone = repo.allocate(&dest, harness.anchor()).unwrap();
        assert_eq!(&clone.head().unwrap(), harness.anchor());
        assert!(clone.is_clean().unwrap());
        assert!(clone.has_commit(harness.anchor()).unwrap());
        clone.release().unwrap();
        assert_eq!(
            repo.recycled_slot_count().unwrap(),
            1,
            "{name} one round-trip -> 1 recycled slot"
        );

        // tip_worktree reflects the upstream main tip (== anchor).
        let wt = repo.tip_worktree("main").unwrap();
        assert_eq!(git(&wt, &["rev-parse", "HEAD"]), harness.anchor().as_str());
    }

    // Pool::clean_all wipes every repo's recycled slots.
    pool.clean_all().unwrap();
    for name in REPO_NAMES {
        assert_eq!(
            pool.repo(name).recycled_slot_count().unwrap(),
            0,
            "{name} cleaned by clean_all"
        );
    }
}
