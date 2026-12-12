//! Shared fixtures and utilities for the randomized fuzz/stress tests
//! (`fuzz_concurrent`, `fuzz_sequential`, `fuzz_reclaim`).
//!
//! Everything here is deterministic given a seed: the PRNG is a pure
//! function of its seed, and the fixture is built with fixed content.
//! Tests print the seed on entry so a failure is reproducible with
//! `CLONE_POOL_FUZZ_SEED=<n>`.
//!
//! Not every test binary uses every helper, so the module allows dead
//! code rather than sprinkling `#[allow]` on individual items.
#![allow(dead_code)]

use std::path::{Path, PathBuf};

use clone_pool::{Pool, Sha};
use tempfile::TempDir;

// Share the pool's repository isolation without exposing a public test API.
#[path = "../../src/git_env.rs"]
mod git_env;

/// Deterministic, seedable PRNG (SplitMix64).
///
/// We hand-roll instead of pulling in `rand` so the fuzz run is a pure,
/// dependency-free function of the seed — the property that makes a
/// failing run reproducible. (For the *sequential* layer, shrinking via
/// `proptest` would be a strict upgrade; the exact reference model gives
/// us most of that benefit by pinpointing the offending op directly.)
pub struct Rng {
    state: u64,
}

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng { state: seed }
    }

    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform in `[0, n)`. Panics if `n == 0`.
    pub fn below(&mut self, n: usize) -> usize {
        assert!(n > 0, "Rng::below(0)");
        (self.next_u64() % n as u64) as usize
    }

    /// True with probability `num/den`.
    pub fn chance(&mut self, num: u32, den: u32) -> bool {
        (self.next_u64() % den as u64) < num as u64
    }

    /// Pick a reference to a random element of a non-empty slice.
    pub fn pick<'a, T>(&mut self, xs: &'a [T]) -> &'a T {
        &xs[self.below(xs.len())]
    }

    /// Pick a random index into a weighted table; returns the chosen
    /// index. `weights` must be non-empty and sum to > 0.
    pub fn weighted(&mut self, weights: &[u32]) -> usize {
        let total: u32 = weights.iter().sum();
        assert!(total > 0, "weighted() with zero total");
        let mut r = (self.next_u64() % total as u64) as u32;
        for (i, &w) in weights.iter().enumerate() {
            if r < w {
                return i;
            }
            r -= w;
        }
        weights.len() - 1
    }

    /// Derive an independent sub-stream seed (e.g. per worker thread).
    pub fn split(&mut self, salt: u64) -> u64 {
        self.next_u64() ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15)
    }
}

/// Read a `usize` knob from the environment, falling back to `default`.
pub fn env_usize(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Read the run seed from `CLONE_POOL_FUZZ_SEED` (an integer, or the
/// literal `random` for a time-derived seed), else `default`.
pub fn env_seed(default: u64) -> u64 {
    match std::env::var("CLONE_POOL_FUZZ_SEED") {
        Ok(v) if v == "random" => {
            // Only used when explicitly requested; keeps the default run
            // deterministic for CI.
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0x0DDB_A11C_0FFE_E123)
        }
        Ok(v) => v.parse().unwrap_or(default),
        Err(_) => default,
    }
}

/// Run a git command in `dir`, asserting success, returning trimmed stdout.
pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = git_env::git_command()
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap_or_else(|e| panic!("failed to spawn git {args:?}: {e}"));
    assert!(
        out.status.success(),
        "git {args:?} in {} failed:\nstdout: {}\nstderr: {}",
        dir.display(),
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// `git` with a fixed committer/author identity, so commits work without
/// relying on the ambient global git config.
pub fn git_commit(dir: &Path, message: &str) -> String {
    git(
        dir,
        &[
            "-c",
            "user.name=Fuzz Tester",
            "-c",
            "user.email=fuzz@example.com",
            "commit",
            "--allow-empty",
            "-m",
            message,
        ],
    );
    git(dir, &["rev-parse", "HEAD"])
}

/// Stage everything and commit; returns the new HEAD sha.
pub fn add_and_commit(dir: &Path, message: &str) -> String {
    git(dir, &["add", "-A"]);
    git_commit(dir, message)
}

/// Names of the repos the fixture creates inside the pool.
pub const REPO_NAMES: &[&str] = &["alpha", "beta"];

/// Feature branches created in the upstream and pulled into each template,
/// giving us several distinct, allocatable tip SHAs beyond `main`.
pub const FEATURE_BRANCHES: &[&str] = &["feat-a", "feat-b", "feat-c"];

/// Shared FF-merge target branch on the upstream, for
/// `push_retained_to_upstream` contention.
pub const MERGE_TARGET: &str = "merge-target";

/// A fully built on-disk fixture for the fuzz tests.
pub struct Harness {
    /// Keeps the temp tree alive for the test's lifetime.
    _tmp: TempDir,
    /// Bare upstream repo — the pool templates' `origin`.
    pub upstream: PathBuf,
    /// Bare "fork" repo — destination for per-PR-head ref pushes.
    pub fork: PathBuf,
    /// The pool umbrella directory passed to `Pool::open`.
    pub pool_dir: PathBuf,
    /// Scratch directory for allocation destinations (outside the pool,
    /// so it never perturbs `recycled_slot_count`).
    pub work_dir: PathBuf,
    /// Allocatable, template-present SHAs: `main` tip first (== anchor),
    /// then each feature branch tip.
    pub shas: Vec<Sha>,
}

impl Harness {
    /// Build the fixture. The content is fixed; `_seed` is accepted for
    /// symmetry and future content randomization but currently unused.
    pub fn setup(_seed: u64) -> Harness {
        let tmp = tempfile::tempdir().expect("tempdir");
        let base = tmp.path().to_path_buf();

        let upstream = base.join("upstream.git");
        let fork = base.join("fork.git");
        let pool_dir = base.join("pool");
        let work_dir = base.join("work");
        let seed_work = base.join("seed-work");
        std::fs::create_dir_all(&work_dir).unwrap();

        // Bare upstream + fork. Deliberately NOT setting
        // `receive.denyNonFastForwards`: `push_retained_to_upstream` enforces
        // fast-forward itself, so the suite exercises that enforcement against
        // an unprotected upstream (see `push_cas_exact_outcomes`).
        git(
            &base,
            &["init", "--bare", "-b", "main", upstream.to_str().unwrap()],
        );
        git(
            &base,
            &["init", "--bare", "-b", "main", fork.to_str().unwrap()],
        );

        // Seed history in a working clone of the upstream.
        git(
            &base,
            &[
                "clone",
                upstream.to_str().unwrap(),
                seed_work.to_str().unwrap(),
            ],
        );
        std::fs::write(seed_work.join("README"), "fuzz fixture\n").unwrap();
        add_and_commit(&seed_work, "c0: initial");
        std::fs::write(seed_work.join("file0"), "0\n").unwrap();
        add_and_commit(&seed_work, "c1");

        // Each feature branch diverges from main at a distinct commit.
        for (i, br) in FEATURE_BRANCHES.iter().enumerate() {
            git(&seed_work, &["checkout", "-b", br, "main"]);
            std::fs::write(seed_work.join(format!("feature-{i}")), format!("{i}\n")).unwrap();
            add_and_commit(&seed_work, &format!("{br}: tip"));
            git(&seed_work, &["checkout", "main"]);
        }
        // Advance main once more so its tip differs from every branch point.
        std::fs::write(seed_work.join("file1"), "1\n").unwrap();
        add_and_commit(&seed_work, "c2: main tip");

        // Publish everything to the upstream, plus the merge target.
        git(&seed_work, &["push", "origin", "main"]);
        for br in FEATURE_BRANCHES {
            git(&seed_work, &["push", "origin", br]);
        }
        git(
            &seed_work,
            &["push", "origin", &format!("main:{MERGE_TARGET}")],
        );

        // Collect the allocatable tip SHAs (main first == future anchor).
        let mut shas = vec![Sha::new(git(&seed_work, &["rev-parse", "main"]))];
        for br in FEATURE_BRANCHES {
            shas.push(Sha::new(git(&seed_work, &["rev-parse", br])));
        }

        // Initialize both repos in the pool and pull every feature branch
        // tip into each template so all `shas` are present pre-fuzz.
        let pool = Pool::open(&pool_dir);
        for name in REPO_NAMES {
            let repo = pool.repo(name);
            repo.init(upstream.to_str().unwrap(), Some("main"))
                .expect("init template");
            for br in FEATURE_BRANCHES {
                repo.ensure_branch(br).expect("ensure_branch");
            }
            // NB: intentionally no manual deepen/unshallow here. `ensure_branch`
            // fetches branch tips at full depth against the mirror, so pool
            // clones aren't shallow — no test in this fixture drives a
            // shallow source. Coverage for importing from a shallow clone
            // lives in `retaining_from_a_shallow_clone_leaves_the_mirror_complete`
            // (tests/unified_mirror.rs).
            assert!(repo.is_initialized(), "repo {name} should be initialized");
        }

        Harness {
            _tmp: tmp,
            upstream,
            fork,
            pool_dir,
            work_dir,
            shas,
        }
    }

    pub fn pool(&self) -> Pool {
        Pool::open(&self.pool_dir)
    }

    /// The anchor commit every clone must contain (== `main` tip).
    pub fn anchor(&self) -> &Sha {
        &self.shas[0]
    }

    pub fn upstream_str(&self) -> &str {
        self.upstream.to_str().unwrap()
    }

    pub fn fork_str(&self) -> &str {
        self.fork.to_str().unwrap()
    }
}

/// Run `cmd`'s git commands with `maintenance.auto=false`, appended to any
/// config the environment already passes this way (`.cargo/config.toml`
/// does). Git's automatic maintenance detaches and keeps writing inside a
/// clone after the command that started it exits, so a test that removes a
/// clone a child process just made could race it.
pub fn without_auto_maintenance(cmd: &mut std::process::Command) -> &mut std::process::Command {
    let n: usize = std::env::var("GIT_CONFIG_COUNT")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    cmd.env("GIT_CONFIG_COUNT", (n + 1).to_string())
        .env(format!("GIT_CONFIG_KEY_{n}"), "maintenance.auto")
        .env(format!("GIT_CONFIG_VALUE_{n}"), "false")
}
