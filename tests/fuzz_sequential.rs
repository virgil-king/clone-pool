//! Sequential, model-based randomized ("fuzz") test for `clone-pool`.
//!
//! The companion to `fuzz_concurrent`: a single thread drives random
//! operations against the pool while maintaining an *exact reference
//! model* of the observable state, and asserts equality after every op.
//! Without concurrency the model can be precise where the concurrent
//! test can only bound — in particular the recycled-slot count is
//! predicted exactly, and precondition errors are asserted to fire (and
//! to leave state unchanged). This is the layer that pins down *logic*
//! bugs with a minimal, deterministic repro (re-run with the printed
//! `CLONE_POOL_FUZZ_SEED`).
//!
//! Slot accounting model (single-threaded, so exact):
//!
//! ```text
//! allocate with a free recycled slot   -> recycled -= 1
//! allocate with no free slot           -> recycled unchanged
//!   (fresh / retain-repo materialization)
//! release                              -> recycled += 1
//! reclaim_in of a given-up clone       -> recycled += 1
//! clean / clean_all                    -> recycled  = 0
//! everything else                      -> recycled unchanged
//! ```
//!
//! Public APIs exercised here that the concurrent test leaves to
//! verification include `testing::allocated_clone_for_tests` and the
//! precondition error paths (bogus ref, adopt of an unallocated path,
//! release of a dirty clone).

mod common;

use std::path::PathBuf;

use clone_pool::{AllocatedClone, Pool, Sha};

use common::{env_seed, env_usize, Harness, Rng, REPO_NAMES};

#[test]
fn sequential_model_fuzz() {
    let seed = env_seed(0x53E9_111A_1B0D_E1F5);
    let iters = env_usize("CLONE_POOL_FUZZ_ITERS", 160);
    eprintln!(
        "sequential_model_fuzz: seed={seed} iters={iters} \
         (reproduce with CLONE_POOL_FUZZ_SEED={seed})"
    );

    let harness = Harness::setup(seed);
    let pool = harness.pool();

    precondition_checks(&harness, &pool);
    model_loop(&harness, &pool, seed, iters);

    eprintln!("sequential_model_fuzz: model held for all {iters} ops (seed={seed})");
}

/// One live clone tracked by the model.
struct Live {
    clone: AllocatedClone,
    sha: Sha,
    repo_idx: usize,
}

fn model_loop(harness: &Harness, pool: &Pool, seed: u64, iters: usize) {
    let mut rng = Rng::new(seed ^ 0xA5A5_A5A5);
    // Expected recycled-slot count per repo.
    let mut free = vec![0usize; REPO_NAMES.len()];
    let mut live: Vec<Live> = Vec::new();
    // SHAs authored + retained during the run, per repo.
    let mut retained: Vec<Vec<Sha>> = REPO_NAMES.iter().map(|_| Vec::new()).collect();
    let ns = "seq";
    let mut dest_n = 0usize;
    const MAX_LIVE: usize = 6;

    // Op weights: 0 alloc, 1 release, 2 reset, 3 reuse, 4 dirty/discard,
    //             5 commit+retain, 6 clean, 7 reclaim, 8 reads.
    const WEIGHTS: [u32; 9] = [12, 8, 6, 6, 5, 5, 2, 2, 6];

    for _ in 0..iters {
        let mut op = rng.weighted(&WEIGHTS);
        if live.len() >= MAX_LIVE && op == 0 {
            op = 1;
        }
        if live.is_empty() && matches!(op, 1..=5 | 8) {
            op = 0;
        }

        match op {
            0 => {
                // allocate, sometimes at a SHA retained earlier this run.
                let repo_idx = rng.below(REPO_NAMES.len());
                let repo = pool.repo(REPO_NAMES[repo_idx]);
                let sha = {
                    let mut chosen = None;
                    if rng.chance(1, 3) && !retained[repo_idx].is_empty() {
                        chosen =
                            Some(retained[repo_idx][rng.below(retained[repo_idx].len())].clone());
                    }
                    chosen.unwrap_or_else(|| harness.shas[rng.below(harness.shas.len())].clone())
                };
                dest_n += 1;
                let dest = harness.work_dir.join(format!("s{dest_n}"));
                let clone = repo.allocate(&dest, &sha).expect("allocate");
                // Model: a free slot is consumed if one exists.
                if free[repo_idx] > 0 {
                    free[repo_idx] -= 1;
                }
                assert_eq!(clone.head().unwrap(), sha, "allocated HEAD == requested");
                assert!(clone.is_clean().unwrap());
                assert!(clone.has_commit(&sha).unwrap());
                assert!(clone.has_commit(harness.anchor()).unwrap());
                live.push(Live {
                    clone,
                    sha,
                    repo_idx,
                });
            }
            1 => {
                let i = rng.below(live.len());
                let l = live.swap_remove(i);
                let path = l.clone.path().to_path_buf();
                l.clone.release().expect("release");
                free[l.repo_idx] += 1;
                assert!(!path.exists(), "released dest removed");
            }
            2 => {
                let i = rng.below(live.len());
                let target = harness.shas[rng.below(harness.shas.len())].clone();
                live[i].clone.reset_to(&target).expect("reset_to");
                assert_eq!(live[i].clone.head().unwrap(), target);
                assert!(live[i].clone.is_clean().unwrap());
                live[i].sha = target;
            }
            3 => {
                let i = rng.below(live.len());
                let target = harness.shas[rng.below(harness.shas.len())].clone();
                live[i].clone.reuse_at(&target).expect("reuse_at");
                assert_eq!(live[i].clone.head().unwrap(), target);
                assert!(live[i].clone.is_clean().unwrap());
                live[i].sha = target;
            }
            4 => {
                let i = rng.below(live.len());
                let p = live[i].clone.path();
                std::fs::write(p.join("README"), "dirty\n").unwrap();
                std::fs::write(p.join("untracked-x"), "u\n").unwrap();
                assert!(live[i].clone.has_uncommitted_changes().unwrap());
                let st = live[i].clone.status().unwrap();
                assert!(!st.modified.is_empty() && !st.untracked.is_empty());
                live[i].clone.discard_changes().expect("discard");
                assert!(live[i].clone.is_clean().unwrap());
                assert_eq!(live[i].clone.head().unwrap(), live[i].sha);
            }
            5 => {
                let i = rng.below(live.len());
                let repo_idx = live[i].repo_idx;
                let repo = pool.repo(REPO_NAMES[repo_idx]);
                let p = live[i].clone.path().to_path_buf();
                dest_n += 1;
                std::fs::write(p.join(format!("art-{dest_n}")), "x\n").unwrap();
                common::add_and_commit(&p, &format!("art {dest_n}"));
                let newsha = live[i].clone.head().unwrap();
                live[i].sha = newsha.clone();
                repo.retain_commits(&live[i].clone, ns, std::slice::from_ref(&newsha))
                    .expect("retain_commits");
                assert!(repo.retain_has_commit(&newsha).unwrap());
                assert!(live[i].clone.stage_retained_commit(&newsha).unwrap());
                assert!(repo.stage_retained_commit(&live[i].clone, &newsha).unwrap());
                retained[repo_idx].push(newsha);
            }
            6 => {
                let repo_idx = rng.below(REPO_NAMES.len());
                pool.repo(REPO_NAMES[repo_idx]).clean().expect("clean");
                free[repo_idx] = 0;
            }
            7 => {
                // reclaim_in: give up one live clone (drop its handle, so
                // nothing uses it) and reclaim its own path as the scope;
                // with none live, the work dir holds no record at all.
                if live.is_empty() {
                    let repo_idx = rng.below(REPO_NAMES.len());
                    let n = pool
                        .repo(REPO_NAMES[repo_idx])
                        .reclaim_in(&harness.work_dir)
                        .expect("reclaim_in");
                    assert_eq!(n, 0, "nothing allocated, nothing reclaimed");
                } else {
                    let l = live.swap_remove(rng.below(live.len()));
                    let path = l.clone.path().to_path_buf();
                    drop(l.clone);
                    let n = pool
                        .repo(REPO_NAMES[l.repo_idx])
                        .reclaim_in(&path)
                        .expect("reclaim_in");
                    assert_eq!(n, 1, "exactly the given-up clone is reclaimed");
                    assert!(!path.exists(), "reclaimed dest removed");
                    free[l.repo_idx] += 1;
                }
            }
            8 => {
                // Read surface + Sha round-trips against a live clone.
                let i = rng.below(live.len());
                let l = &live[i];
                assert_eq!(l.clone.resolve("HEAD").unwrap(), l.sha);
                let owner = pool.repo(REPO_NAMES[l.repo_idx]);
                assert_eq!(owner.adopt(l.clone.path()).unwrap().path(), l.clone.path());
                let known = &harness.shas[rng.below(harness.shas.len())];
                assert_eq!(&owner.resolve(known).unwrap(), known);
                let raw = l.sha.as_str().to_string();
                assert_eq!(Sha::from(raw.as_str()), l.sha);
                assert_eq!(l.sha.clone().into_string(), raw);
                assert_eq!(format!("{}", l.sha), raw);
            }
            _ => unreachable!(),
        }

        // ---- exact oracle: recycled slot count matches the model, and
        // every live clone is still where the model says ----
        for (idx, name) in REPO_NAMES.iter().enumerate() {
            assert_eq!(
                pool.repo(name).recycled_slot_count().unwrap(),
                free[idx],
                "{name}: recycled slot count diverged from model"
            );
        }
        for l in &live {
            assert!(l.clone.path().exists());
            assert_eq!(
                l.clone.head().unwrap(),
                l.sha,
                "live clone moved off its SHA"
            );
            assert!(l.clone.is_clean().unwrap());
            assert!(l.clone.has_commit(harness.anchor()).unwrap());
        }
    }

    // Drain and confirm the terminal model.
    for l in live.drain(..) {
        l.clone.release().expect("final release");
        free[l.repo_idx] += 1;
    }
    for (idx, name) in REPO_NAMES.iter().enumerate() {
        assert_eq!(pool.repo(name).recycled_slot_count().unwrap(), free[idx]);
    }
    pool.clean_all().expect("clean_all");
    for name in REPO_NAMES {
        assert_eq!(pool.repo(name).recycled_slot_count().unwrap(), 0);
    }
}

/// Precondition / error-path coverage with deterministic oracles.
fn precondition_checks(harness: &Harness, pool: &Pool) {
    let repo = pool.repo(REPO_NAMES[0]);

    // Unresolvable ref -> terminal CloneError.
    let err = repo.resolve("no-such-ref-zzz").expect_err("bogus ref");
    assert!(!err.is_retryable(), "UnresolvableRef is terminal");
    assert!(err.to_string().contains("no-such-ref-zzz"));

    // allocate at a bogus commit fails and creates no recycled slot.
    let before = repo.recycled_slot_count().unwrap();
    let bogus = Sha::new("0".repeat(40));
    assert!(repo
        .allocate(&harness.work_dir.join("bogus"), &bogus)
        .is_err());
    assert_eq!(repo.recycled_slot_count().unwrap(), before);

    // adopt of a path the pool never allocated -> error.
    assert!(repo
        .adopt(harness.work_dir.join("never-allocated"))
        .is_err());

    // release of a dirty clone fails; we recover the handle via adopt,
    // clean it, and release successfully (slot accounting intact).
    let dest = harness.work_dir.join("dirty-release");
    let clone = repo.allocate(&dest, harness.anchor()).expect("allocate");
    std::fs::write(dest.join("README"), "dirty\n").unwrap();
    assert!(
        clone.release().is_err(),
        "release must reject dirty tracked files"
    );
    // `release` consumed the handle but the on-disk allocation survives.
    let readopted = repo.adopt(&dest).expect("re-adopt after failed release");
    readopted.discard_changes().expect("discard");
    assert!(readopted.is_clean().unwrap());
    readopted.release().expect("clean release");
    assert_eq!(repo.recycled_slot_count().unwrap(), before + 1);
    repo.clean().expect("clean");
    assert_eq!(repo.recycled_slot_count().unwrap(), 0);

    // testing::allocated_clone_for_tests builds a handle from raw fields.
    let p: PathBuf = harness.work_dir.join("synthetic");
    let handle =
        clone_pool::testing::allocated_clone_for_tests(p.clone(), repo.root().to_path_buf());
    assert_eq!(handle.path(), p);
}
