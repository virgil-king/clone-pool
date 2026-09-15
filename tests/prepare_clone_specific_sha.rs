//! Regression test for issue #94: `prepare_clone` must fetch the
//! *specific resolved sha* from the template, not whatever happens to
//! be at template's HEAD/master.
//!
//! Bug shape (post-#86 `materialize_allocation` `RecycledSlot` arm).
//!
//! ```text
//!   let resolved = resolve_input_to_sha(template, base_commit)?;
//!   prepare_clone(dest, template, &resolved)
//! ```
//!
//! `prepare_clone` used to fetch from template *without a refspec*:
//!
//! ```text
//!   run_git(dest, &["fetch", template_str])
//! ```
//!
//! `git fetch <local-path>` with no refspec fetches the source's
//! HEAD-branch tip. But `resolve_input_to_sha` consults *origin*
//! (via ls-remote), so the resolved sha can disagree with
//! `template`'s local `refs/heads/master`:
//!
//! - `resolve_input_to_sha`'s sha-direct fetch lands a commit in
//!   template's ODB *without* updating any `refs/heads/*` (it uses
//!   `--no-write-fetch-head` precisely so concurrent allocators
//!   don't race on local refs).
//! - So template's ODB can hold sha-B while template's
//!   `refs/heads/master` still points at sha-A.
//! - A subsequent `allocate(_, "master")` on the `RecycledSlot` path
//!   resolves "master" → sha-B (via ls-remote against origin), then
//!   `prepare_clone` fetches *template's master* (sha-A), and the
//!   final `reset_to(dest, sha-B)` fails with "fatal: reference is
//!   not a tree" because sha-B never landed in dest's ODB.
//!
//! Fix: make `prepare_clone`'s fetch sha-direct so it pulls exactly
//! the requested commit regardless of template's stale local refs.

use clone_pool::Pool;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::tempdir;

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

/// Build a bare upstream with one commit on `master` and return its
/// path plus the SHA at `master`.
fn make_bare_with_initial_commit(root: &Path) -> (PathBuf, String) {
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

    let sha_a = git_stdout(&bare, &["rev-parse", "refs/heads/master"]);
    (bare, sha_a)
}

/// Advance the bare upstream's `master` by one commit without going
/// through the clone-pool API. Returns the new sha.
fn advance_bare_one_commit(bare: &Path, parent_sha: &str, blob_contents: &str) -> String {
    use std::io::Write;
    let mut child = Command::new("git")
        .args(["hash-object", "-w", "--stdin"])
        .current_dir(bare)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(blob_contents.as_bytes())
        .unwrap();
    let blob_out = child.wait_with_output().unwrap();
    assert!(blob_out.status.success());
    let blob_sha = String::from_utf8_lossy(&blob_out.stdout).trim().to_string();

    let mut tree_child = Command::new("git")
        .args(["mktree"])
        .current_dir(bare)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    {
        let entry = format!("100644 blob {blob_sha}\tNEW.txt\n");
        tree_child
            .stdin
            .as_mut()
            .unwrap()
            .write_all(entry.as_bytes())
            .unwrap();
    }
    let tree_out = tree_child.wait_with_output().unwrap();
    assert!(tree_out.status.success());
    let tree_sha = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();

    let commit_out = Command::new("git")
        .args(["commit-tree", &tree_sha, "-p", parent_sha, "-m", "advance"])
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .current_dir(bare)
        .output()
        .unwrap();
    assert!(commit_out.status.success());
    let new_sha = String::from_utf8_lossy(&commit_out.stdout)
        .trim()
        .to_string();

    run_git(
        bare,
        &["update-ref", "refs/heads/master", &new_sha, parent_sha],
    );
    new_sha
}

/// `prepare_clone` must use a sha-direct refspec when fetching from
/// the template, so a recycled slot's missing commit is landed even
/// when template's local `refs/heads/master` lags origin.
///
/// Disk-state recipe (drives the `RecycledSlot` branch with a slot
/// whose ODB lacks the resolved sha and a template whose ODB carries
/// the sha but whose local refs/heads/master still points elsewhere):
///
/// 1. Bootstrap pool at sha-A. Template's `refs/heads/master` = sha-A.
/// 2. Allocate `to_recycle` at sha-A *before* the bare advances. This
///    clones template via local-mode `git clone`, which hardlinks
///    template's then-current `objects/` into the clone. Critically,
///    those hardlinks pin a snapshot of template's ODB at sha-A
///    only — later additions to template's ODB do not retroactively
///    appear in this clone.
/// 3. Advance the bare to sha-B.
/// 4. Allocate `sha_b_holder` at sha-B (kept alive across the test).
///    Goes through `FreshClone` → `resolve_input_to_sha`'s sha-direct
///    fetch lands sha-B in template's ODB, but does *not* update
///    `template/refs/heads/master`. The fresh clone then copies
///    template's (now sha-B-containing) `objects/` into the holder
///    via hardlinks. The holder is kept alive so it cannot be
///    recycled into a slot that would short-circuit
///    `take_free_slot`'s sha-B preference scan.
/// 5. Release `to_recycle` → one recycled slot in `clones/`. The
///    slot's `objects/` is still the sha-A-only hardlink snapshot
///    from step 2; sha-B is *not* in the slot's ODB.
/// 6. Allocate `final_dest` at the refname `"master"`:
///     - `take_free_slot("master")` iterates the slots. For the sha-A
///       slot, `has_commit(slot, "master")` resolves the slot's local
///       `refs/heads/master` (carried by the clone) → matches.
///       The slot is renamed onto `final_dest`.
///     - `materialize_allocation` falls through retain (empty) and
///       calls `resolve_input_to_sha(template, "master")`:
///       ls-remote against origin returns sha-B; template's ODB
///       already has sha-B (landed in step 4), so the resolver
///       returns sha-B without a fetch.
///     - `prepare_clone(final_dest, template, sha-B)` runs:
///         - `has_commit(final_dest, sha-B)` → false (the snapshot
///           the slot inherited is sha-A only).
///         - Pre-fix: `git fetch <template>` with no refspec follows
///           template's HEAD-branch tip = `refs/heads/master` =
///           sha-A. sha-B does not land in final_dest's ODB.
///         - `reset_to(final_dest, sha-B)` → `git checkout --detach
///           sha-B` fails with "fatal: reference is not a tree" or
///           similar.
///     - Post-fix: sha-direct fetch lands sha-B in final_dest's ODB
///       → `reset_to` succeeds.
#[test]
fn prepare_clone_uses_sha_direct_refspec_when_template_refs_lag() {
    let tmp = tempdir().unwrap();

    // 1) Bare at sha-A; pool initialized.
    let (bare, sha_a) = make_bare_with_initial_commit(tmp.path());
    let pool_root = tmp.path().join("pool");
    let pool = Pool::open(&pool_root).repo("myrepo");
    let initialized = pool
        .init(bare.to_str().unwrap(), Some("master"))
        .expect("template init must succeed");
    assert_eq!(initialized.as_str(), sha_a);

    // 2) Allocate `to_recycle` at sha-A BEFORE the bare advances.
    //    The clone's ODB is now a hardlink snapshot of template at
    //    sha-A. Future additions to template's ODB do not retroactively
    //    appear in this clone.
    let to_recycle_dest = tmp.path().join("to-recycle");
    let to_recycle = pool
        .allocate(&to_recycle_dest, &sha_a)
        .expect("allocate(to-recycle) must succeed");

    // 3) Bare advances to sha-B. Template is untouched.
    let sha_b = advance_bare_one_commit(&bare, &sha_a, "advance to B\n");
    assert_ne!(sha_a, sha_b);

    // 4) Allocate at sha-B. The FreshClone path runs
    //    `resolve_input_to_sha`, whose sha-direct fetch lands sha-B in
    //    template's ODB *without* updating template's refs/heads/master.
    //    Keep this allocation alive so it never recycles into a slot
    //    carrying sha-B (which would let `take_free_slot` prefer it
    //    over the sha-A slot below and bypass the bug entirely).
    let sha_b_holder_dest = tmp.path().join("sha-b-holder");
    let sha_b_holder = pool
        .allocate(&sha_b_holder_dest, &sha_b)
        .expect("allocate(sha_b_holder) must succeed");

    // Verify the bug-trigger preconditions on the template: ODB carries
    // sha-B (so the resolver will return sha-B from `has_commit`
    // without a fresh fetch), but refs/heads/master still points at
    // sha-A (so a no-refspec `git fetch <template>` would only pull
    // sha-A).
    let template = pool.template_path();
    let template_has_sha_b = Command::new("git")
        .args(["cat-file", "-e", &sha_b])
        .current_dir(&template)
        .status()
        .unwrap();
    assert!(
        template_has_sha_b.success(),
        "test setup: template's ODB must carry sha-B"
    );
    let template_master = git_stdout(&template, &["rev-parse", "refs/heads/master"]);
    assert_eq!(
        template_master, sha_a,
        "test setup: template's refs/heads/master must still point at \
         sha-A so a no-refspec fetch from template would only land sha-A"
    );

    // 5) Release `to_recycle` → produces a recycled slot whose `objects/`
    //    is the sha-A-only hardlink snapshot from step 2. Critically,
    //    sha-B is *not* in the slot's ODB even though it is in
    //    template's ODB now.
    to_recycle.release().expect("release must succeed");

    // 6) Now allocate at the refname "master". Resolver returns sha-B
    //    (via ls-remote against origin). `prepare_clone` must land
    //    sha-B in the recycled-slot dest before the final reset.
    let final_dest = tmp.path().join("final-dest");
    let result = pool.allocate(&final_dest, "master");

    let clone = result.expect(
        "allocate(master) on the RecycledSlot path must land sha-B in \
         dest's ODB before reset_to; a failure here means `prepare_clone` \
         fetched template's stale refs/heads/master (sha-A) instead of \
         the resolved sha (sha-B)",
    );
    let head_on_dest = git_stdout(&final_dest, &["rev-parse", "HEAD"]);
    assert_eq!(
        head_on_dest, sha_b,
        "final clone must be checked out at the origin-current master \
         (sha-B), not the template's stale-local-master (sha-A)"
    );

    drop(clone);
    drop(sha_b_holder);
}
