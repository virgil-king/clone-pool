//! Smoke test for clone-pool internal tracing (#57, clone-pool half).
//!
//! Task #57 added `tracing::info!`/`debug!`/`warn!` calls at every entry,
//! decision point, and error path inside `allocate` /
//! `materialize_allocation` and friends so an operator scanning the log can
//! pinpoint exactly which step is running and what failed — no gdb / no
//! events-DB probing required.
//!
//! This test installs an in-process tracing subscriber that captures all
//! tracing output into a shared buffer, runs one successful
//! `RepoPool::allocate` end-to-end against a fixture pool, and asserts the
//! expected sequence of log markers shows up in order. It is the regression
//! guard for "someone deletes a tracing line by mistake; next dogfood stall
//! takes hours again".

use clone_pool::Pool;
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex, OnceLock};
use tracing_subscriber::fmt::MakeWriter;

// ── Shared-buffer log capture ───────────────────────────────────────────────
//
// Tracing's global default subscriber can only be installed once per process.
// We install it on the first test that needs it, pointed at a process-global
// `Mutex<Vec<u8>>` buffer. Each test that wants to capture logs drains the
// buffer, runs its workload, then snapshots whatever was written. Tests in
// this file run serially under `cargo test -- --test-threads=1` per the
// convention; the smoke harness pins ordering with a coarse-grained Mutex.

static CAPTURE_BUF: OnceLock<Arc<Mutex<Vec<u8>>>> = OnceLock::new();
static CAPTURE_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

fn capture_buf() -> Arc<Mutex<Vec<u8>>> {
    CAPTURE_BUF
        .get_or_init(|| Arc::new(Mutex::new(Vec::new())))
        .clone()
}

fn capture_lock() -> &'static Mutex<()> {
    CAPTURE_LOCK.get_or_init(|| Mutex::new(()))
}

#[derive(Clone)]
struct BufferWriter(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for BufferWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut g = self.0.lock().unwrap();
        g.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> MakeWriter<'a> for BufferWriter {
    type Writer = BufferWriter;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

fn install_global_subscriber_once() {
    use std::sync::Once;
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let writer = BufferWriter(capture_buf());
        let subscriber = tracing_subscriber::fmt()
            .with_writer(writer)
            .with_max_level(tracing::Level::DEBUG)
            .with_target(true)
            .without_time()
            .finish();
        // If another test already installed a global subscriber, that's a
        // genuine collision -- panic so the conflict is visible.
        tracing::subscriber::set_global_default(subscriber)
            .expect("internal_tracing_smoke must own the global tracing subscriber");
    });
}

// ── Git fixture helpers ─────────────────────────────────────────────────────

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
    assert!(out.status.success(), "git {args:?} failed");
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Build a bare upstream with one commit on `master` and return its path
/// plus the SHA at `master`.
fn make_bare_with_initial_commit(root: &Path) -> (std::path::PathBuf, String) {
    let bare = root.join("upstream.git");
    Command::new("git")
        .args(["init", "--bare", "--initial-branch=master"])
        .arg(&bare)
        .output()
        .unwrap();

    let work = root.join("upstream-work");
    Command::new("git")
        .args(["clone"])
        .arg(&bare)
        .arg(&work)
        .output()
        .unwrap();
    run_git(&work, &["config", "user.email", "test@example.com"]);
    run_git(&work, &["config", "user.name", "Test"]);
    run_git(&work, &["checkout", "-B", "master"]);
    std::fs::write(work.join("README.md"), "# initial\n").unwrap();
    run_git(&work, &["add", "."]);
    run_git(&work, &["commit", "-m", "initial"]);
    run_git(&work, &["push", "-u", "origin", "master"]);

    let sha = git_stdout(&bare, &["rev-parse", "refs/heads/master"]);
    (bare, sha)
}

// ── The smoke tests ─────────────────────────────────────────────────────────

/// Verify that one successful `RepoPool::allocate` emits the expected
/// ordered sequence of tracing markers. This is the operator-visible
/// breadcrumb trail; deleting any marker means the dogfood log loses a
/// load-bearing diagnostic line.
#[test]
fn allocate_emits_expected_log_sequence() {
    let _g = capture_lock().lock().unwrap();
    install_global_subscriber_once();
    let buf = capture_buf();
    buf.lock().unwrap().clear();

    let tmp = tempfile::tempdir().unwrap();
    let (bare, sha) = make_bare_with_initial_commit(tmp.path());

    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master"))
        .expect("template init must succeed");

    let dest = tmp.path().join("clone-a");
    // Use the refname so resolve_input_to_sha runs (FreshClone path).
    let clone = pool
        .allocate(&dest, "master")
        .expect("allocate must succeed");

    // Pin: clone is checked out at the sha.
    let head = git_stdout(&dest, &["rev-parse", "HEAD"]);
    assert_eq!(head, sha);
    drop(clone);

    let captured = String::from_utf8(buf.lock().unwrap().clone()).expect("utf-8");

    // Expected breadcrumbs, in order. Substring matches tolerate the
    // structured-field formatting tracing_subscriber emits.
    let expected_in_order = [
        "allocate: entry",
        "allocate: acquiring pool lock",
        "PoolLock: acquiring flock",
        "PoolLock: flock acquired",
        "allocate: pool lock held; entering claim phase",
        "allocate: claim resolved",
        "allocate: entering lock-free finishing phase",
        "materialize_allocation: entry",
        "materialize: FreshClone - probing retain",
        "materialize: FreshClone - resolving and cloning from template",
        "resolve_input_to_sha: resolved",
        "clone_local: entry",
        "clone_local: completed",
        "materialize: prepare_clone (FreshClone)",
        "prepare_clone: entry",
        "reset_to: entry",
        "allocate: materialization complete",
    ];
    let mut cursor = 0usize;
    for needle in expected_in_order {
        match captured[cursor..].find(needle) {
            Some(idx) => {
                cursor += idx + needle.len();
            }
            None => {
                panic!(
                    "tracing output missing expected breadcrumb {needle:?} \
                     after byte {cursor} in captured log; full capture follows:\n{captured}"
                );
            }
        }
    }
}

/// Verify that a failure path (unresolvable ref) emits the operator-visible
/// warn/error breadcrumbs that point at the failure mode.
#[test]
fn allocate_failure_emits_warn_breadcrumbs() {
    let _g = capture_lock().lock().unwrap();
    install_global_subscriber_once();
    let buf = capture_buf();
    buf.lock().unwrap().clear();

    let tmp = tempfile::tempdir().unwrap();
    let (bare, _sha) = make_bare_with_initial_commit(tmp.path());

    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    pool.init(bare.to_str().unwrap(), Some("master"))
        .expect("template init must succeed");

    let dest = tmp.path().join("clone-bad");
    let res = pool.allocate(&dest, "definitely-not-a-real-ref-xyz");
    assert!(res.is_err(), "allocate with bad ref must return Err");

    let captured = String::from_utf8(buf.lock().unwrap().clone()).expect("utf-8");

    // Operator-visible markers for the failure path. Order isn't pinned
    // beyond entry-before-warn, but each substring must be present.
    let expected_substrings = [
        "allocate: entry",
        "definitely-not-a-real-ref-xyz",
        "allocate: failed in materialization phase",
    ];
    for needle in expected_substrings {
        assert!(
            captured.contains(needle),
            "failure log missing breadcrumb {needle:?}; full capture follows:\n{captured}"
        );
    }
}
