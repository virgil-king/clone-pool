# clone-pool Storage Rework Implementation Plan

> **Historical planning record — not current-behavior documentation.** This
> plan captures the task breakdown drafted before execution; it is not
> rewritten to match what execution found. Known respects in which it is
> superseded:
>
> - The worktree/branch named below (`.worktrees/codex-review-write-through`,
>   `review/write-through-read-view`) is not where the work landed.
> - The `GIT_CONFIG_COUNT`/`GIT_CONFIG_KEY_0`/`GIT_CONFIG_VALUE_0` hooks
>   workaround this plan mandates before every test command is unneeded: the
>   suite isolates itself from global git hooks via `.cargo/config.toml`, and
>   plain `cargo test` is correct.
> - The `git update-ref --stdin -z` stdin payload this plan specifies for
>   `reftxn.rs` (the `update\0<refname>\0...` framing) does not parse: git's
>   `-z` protocol separates the command word from the refname with a space,
>   not a NUL. `src/reftxn.rs` uses the working framing.
>
> For what the code does now, see `README.md` and the rustdoc.
>
> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Rework clone-pool's storage mechanism so the unified-mirror + write-through-ledger architecture actually holds its invariants, fixing the correctness bugs two independent reviews reproduced.

**Architecture:** One non-shallow bare mirror (`pool.git`) per repo is the single object store. Ref mutations go through git's own compare-and-swap transactions rather than hand-rolled locking; objects enter the mirror only by fetch, never push, and only after their source is proven non-shallow; retention namespaces stay recursive but encode so no ref path can ever be a prefix of another; and `reachable` answers one narrow question while read views hold their own retention lease.

**Tech Stack:** Rust 2021, `std::process::Command` shelling to git (no git library), `tracing` for logs, `tempfile` in tests.

**Spec:** `docs/2026-09-14-clone-pool-storage-rework.md`

## Global Constraints

- Toolchain is pinned by `rust-toolchain.toml` on main. Do not change it.
- Docs ship in the same commit as the code they describe (`CLAUDE.md`). If a change makes a README line or rustdoc statement false, fix it in that commit.
- Never narrate history in docs or comments — no "previously", "no longer", "used to". State current behavior only (`CLAUDE.md`).
- No internal task numbers or bare commit SHAs in docs or comments (`CLAUDE.md`).
- Work happens in the existing worktree `/home/virgil/clone-pool/.worktrees/codex-review-write-through` on branch `review/write-through-read-view`. Do not create another worktree; do not merge to main.
- **Running tests on this machine:** the global git hook at `~/.config/git/hooks` fires inside the suite's throwaway temp repos and fails 3 tests. Run every test command as:
  `GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/tmp/empty-hooks cargo test`
  after `mkdir -p /tmp/empty-hooks`. This is environmental and tracked separately — do not "fix" it in this plan.
- The pre-commit hook runs fmt + build + clippy over the whole crate. Run `cargo fmt --all` before each commit.

---

### Task 1: Delete the legacy two-repo layout

The dual-layout dispatch is the largest source of the routing bugs and it makes every later task touch two code paths instead of one. Delete it first so everything after has one shape to change.

**Files:**
- Modify: `src/lib.rs` — remove `template_dir` (76), `is_unified` (117), `retain_target` (138), `retain_repo_path` (92), `shallow_clone` (973), `ensure_pool_branch` (1067); simplify `source_repo` (127); fold `init_unified` into `init`
- Modify: `README.md` — "Pool layout" section (20-95): delete the legacy tree and the "legacy/unified" framing; `pool.git` is the layout
- Test: `tests/unified_read_view.rs` — delete `init_unified_refuses_and_does_not_clobber_existing_legacy_pool`

**Interfaces:**
- Consumes: nothing.
- Produces: `fn source_repo(repo_dir: &Path) -> PathBuf` (returns `mirror_dir(repo_dir)` unconditionally); `RepoPool::init(&self, source_url: &str, branch: &str) -> Result<Sha, CloneError>` (was `init_unified`; `branch` is now required, no `Option`).

- [ ] **Step 1: Delete the test that asserts legacy coexistence**

Remove `init_unified_refuses_and_does_not_clobber_existing_legacy_pool` from `tests/unified_read_view.rs` entirely. It asserts a behavior the layout no longer has.

- [ ] **Step 2: Collapse the two path helpers into one**

In `src/lib.rs`, replace `source_repo` and delete `retain_target`, `template_dir`, `retain_repo_path`, `is_unified`:

```rust
/// The pool's object store: the non-shallow bare mirror at
/// `<repo_dir>/pool.git/`. Fresh slots clone from it, read views root in
/// it, `origin` resolves against it, and the retained-WIP and merged
/// ledger refs live in it.
fn source_repo(repo_dir: &Path) -> PathBuf {
    mirror_dir(repo_dir)
}
```

Then replace every `retain_target(repo_dir)` call (17 sites) with `source_repo(repo_dir)`, and delete the 5 `is_unified(...)` branches, keeping the unified arm of each.

- [ ] **Step 3: Make `init` the only initializer**

Delete `RepoPool::init_unified`, `RepoPool::is_unified`, and `RepoPool::template_path`. Replace `RepoPool::init`:

```rust
    /// Initialize this repo: build the non-shallow bare mirror
    /// (`<repo_dir>/pool.git/`) for `branch`, which holds the origin
    /// tips, the retained-WIP refs, and the durable merged ledger, and
    /// which fresh slots clone from and read views root in. Returns the
    /// branch's resolved SHA. Idempotent: on an existing pool it just
    /// ensures `branch`.
    pub fn init(&self, source_url: &str, branch: &str) -> Result<Sha, CloneError> {
        ensure_pool_mirror(&self.root, source_url, branch).map(Sha::new)
    }
```

Delete the legacy-refusal block inside `ensure_pool_mirror` (it exists only to refuse a layout that can no longer exist).

- [ ] **Step 4: Build and fix every call site the deletions break**

Run: `cargo build --all-targets 2>&1 | head -40`
Expected: errors naming each remaining reference to the deleted items. Fix each by using `source_repo` / `init`. Repeat until it builds. `tests/` and `src/bin/` are included — expect `AllocatedClone::fetch_from_template` and `RepoPool::tip_worktree` to need their template references repointed at the mirror.

- [ ] **Step 5: Update the README**

In `README.md`, replace the "Pool layout" tree and the sentence "The layout above is the **legacy** one; a repo can instead be initialized in the unified layout below." with a single layout:

```
<pool-dir>/
└── <name>/
    ├── pool.git/          # non-shallow bare mirror: origin tips,
    │                      #   refs/retained/wip/**    (in-flight WIP),
    │                      #   refs/retained/merged/** (durable ledger)
    ├── clones/            # recycled slots, numbered 0, 1, 2, ...
    ├── allocated/         # JSON record per live allocation
    ├── read-<digest>/     # detached read-view worktrees, one per (owner, branch)
    ├── anchor             # commit every released clone must contain
    └── lock               # flock target for serializing allocate/release/clean
```

Delete the "### Unified layout" heading and fold its prose into the section, dropping every sentence that contrasts the two layouts.

- [ ] **Step 6: Run the suite**

Run: `mkdir -p /tmp/empty-hooks && GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/tmp/empty-hooks cargo test`
Expected: PASS. Any test that initialized a legacy pool must now call `init(url, branch)`.

- [ ] **Step 7: Commit**

```bash
cargo fmt --all
git add -A src/ tests/ README.md
git commit -m "refactor: make the bare mirror the only pool layout"
```

---

### Task 2: Collision-free retention namespace encoding

A namespace component and a `<sha>` leaf are drawn from the same string space today, so a namespace can be crafted to equal another write's sha and produce a git directory/file ref conflict. Terminating every namespace component with a character no hex sha can contain removes that at any depth.

**Files:**
- Create: `src/refname.rs`
- Modify: `src/lib.rs` — add `mod refname;` near the top

**Interfaces:**
- Consumes: nothing.
- Produces:
  - `pub(crate) fn encode_namespace(namespace: &str) -> Result<String, io::Error>` — `"proj-a/pr-3"` → `"proj-a,/pr-3,"`
  - `pub(crate) fn wip_ref(namespace: &str, sha: &str) -> Result<String, io::Error>` — → `"refs/retained/wip/proj-a,/pr-3,/<sha>"`
  - `pub(crate) fn wip_prefix(namespace: &str) -> Result<String, io::Error>` — → `"refs/retained/wip/proj-a,/pr-3,/"`
  - `pub(crate) fn merged_ref(sha: &str) -> String` — → `"refs/retained/merged/<sha>"`
  - `pub(crate) const MERGED_PREFIX: &str = "refs/retained/merged/";`
  - `pub(crate) const WIP_PREFIX: &str = "refs/retained/wip/";`

- [ ] **Step 1: Write the failing tests**

Create `src/refname.rs`:

```rust
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_namespace_component_can_never_equal_a_sha_leaf() {
        // The collision: namespace "proj-a" retaining sha X writes
        // .../proj-a,/X, and a namespace that embeds X as its own
        // component writes .../proj-a,/X,/Y — distinct, because the
        // encoded component keeps its terminator and the sha never has one.
        let sha_x = "aaaa1111111111111111111111111111111111aa";
        let sha_y = "bbbb2222222222222222222222222222222222bb";
        let victim = wip_ref("proj-a", sha_x).unwrap();
        let attacker = wip_ref(&format!("proj-a/{sha_x}"), sha_y).unwrap();
        assert!(
            !attacker.starts_with(&format!("{victim}/")),
            "{attacker} must not extend past {victim}"
        );
    }

    #[test]
    fn encoding_is_injective_across_component_boundaries() {
        // One component containing a comma must not collide with two components.
        assert_ne!(encode_namespace("a,b").unwrap(), encode_namespace("a/b").unwrap());
        assert_eq!(encode_namespace("a,b").unwrap(), "a,,b,");
        assert_eq!(encode_namespace("a/b").unwrap(), "a,/b,");
    }

    #[test]
    fn a_namespace_can_never_reach_the_merged_ledger() {
        for ns in ["merged", "merged/pr-1", "../merged"] {
            let r = wip_ref(ns, "cccc3333333333333333333333333333333333cc").unwrap();
            assert!(r.starts_with(WIP_PREFIX), "{r}");
            assert!(!r.starts_with(MERGED_PREFIX), "{r}");
        }
    }

    #[test]
    fn empty_namespaces_and_empty_components_are_refused() {
        for ns in ["", "a//b", "/a", "a/"] {
            assert!(encode_namespace(ns).is_err(), "{ns:?} must be refused");
        }
    }

    #[test]
    fn prefix_is_the_ref_path_minus_the_sha() {
        let sha = "dddd4444444444444444444444444444444444dd";
        let r = wip_ref("proj-a/pr-3", sha).unwrap();
        let p = wip_prefix("proj-a/pr-3").unwrap();
        assert_eq!(r, format!("{p}{sha}"));
    }
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test --lib refname 2>&1 | head -20`
Expected: FAIL — `cannot find function encode_namespace`.

- [ ] **Step 3: Implement the module**

Prepend to `src/refname.rs`:

```rust
//! Ref-path construction for retained commits.
//!
//! Retention namespaces are caller-chosen and may be hierarchical
//! (`"proj-a/pr-3"`), while the ref a namespace anchors ends in a raw hex
//! sha. Both would otherwise occupy the same ref-path address space, and
//! git refuses a ref that is a prefix of another ref (a directory/file
//! conflict), so a namespace able to name a sha could block or collide
//! with the ref that sha needs.
//!
//! Every namespace component is therefore terminated with `,`, escaping
//! any literal `,` by doubling it. A hex sha can never contain `,`, so an
//! encoded component and a sha leaf are drawn from disjoint sets and no
//! ref path can be a prefix of another — at any depth, so namespaces stay
//! freely recursive. Encoding is injective, so a namespace round-trips.

use std::io;

pub(crate) const WIP_PREFIX: &str = "refs/retained/wip/";
pub(crate) const MERGED_PREFIX: &str = "refs/retained/merged/";

/// Encode a caller namespace into ref-path components, each terminated
/// with `,`. Trailing separator included: the result is a path prefix.
pub(crate) fn encode_namespace(namespace: &str) -> Result<String, io::Error> {
    if namespace.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "namespace must not be empty",
        ));
    }
    let mut out = String::with_capacity(namespace.len() + 8);
    for component in namespace.split('/') {
        if component.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("namespace {namespace:?} has an empty component"),
            ));
        }
        out.push_str(&component.replace(',', ",,"));
        out.push(',');
        out.push('/');
    }
    out.pop();
    Ok(out)
}

/// The ref anchoring `sha` under `namespace`.
pub(crate) fn wip_ref(namespace: &str, sha: &str) -> Result<String, io::Error> {
    Ok(format!("{}{}", wip_prefix(namespace)?, sha))
}

/// Every ref under `namespace`, as a ref-path prefix ending in `/`.
pub(crate) fn wip_prefix(namespace: &str) -> Result<String, io::Error> {
    Ok(format!("{WIP_PREFIX}{}/", encode_namespace(namespace)?))
}

/// The durable ledger entry for `sha`.
pub(crate) fn merged_ref(sha: &str) -> String {
    format!("{MERGED_PREFIX}{sha}")
}
```

Add `mod refname;` to `src/lib.rs` beside the other module declarations.

- [ ] **Step 4: Run to verify it passes**

Run: `cargo test --lib refname`
Expected: PASS, 5 tests.

- [ ] **Step 5: Commit**

```bash
cargo fmt --all
git add src/refname.rs src/lib.rs
git commit -m "feat: collision-free encoding for retention namespaces"
```

---

### Task 3: Git-native ref transactions

`update-ref --stdin` applies a batch atomically and supports compare-and-swap, which replaces both the hand-rolled retain lock around ref writes and the one-at-a-time delete loop that can half-succeed.

**Files:**
- Create: `src/reftxn.rs`
- Modify: `src/lib.rs` — add `mod reftxn;`

**Interfaces:**
- Consumes: nothing.
- Produces:
  - `pub(crate) fn create_ref(dir: &Path, refname: &str, sha: &str) -> io::Result<bool>` — CAS create; `Ok(false)` if it already exists at a different value, `Ok(true)` if created or already at `sha`
  - `pub(crate) fn set_ref(dir: &Path, refname: &str, sha: &str) -> io::Result<()>` — unconditional set (idempotent)
  - `pub(crate) fn delete_refs(dir: &Path, refnames: &[String]) -> io::Result<()>` — one transaction, all or nothing

- [ ] **Step 1: Write the failing tests**

Create `src/reftxn.rs` with:

```rust
#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn bare(dir: &std::path::Path) -> std::path::PathBuf {
        let repo = dir.join("r.git");
        Command::new("git").args(["init", "-q", "--bare"]).arg(&repo).output().unwrap();
        repo
    }

    fn blob(repo: &std::path::Path, content: &str) -> String {
        let out = Command::new("git")
            .args(["hash-object", "-w", "--stdin"])
            .current_dir(repo)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut c| {
                use std::io::Write;
                c.stdin.as_mut().unwrap().write_all(content.as_bytes())?;
                c.wait_with_output()
            })
            .unwrap();
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    #[test]
    fn create_ref_is_idempotent_and_refuses_a_conflicting_value() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = bare(tmp.path());
        let a = blob(&repo, "a");
        let b = blob(&repo, "b");
        assert!(create_ref(&repo, "refs/t/x", &a).unwrap(), "first create");
        assert!(create_ref(&repo, "refs/t/x", &a).unwrap(), "same value is a no-op");
        assert!(!create_ref(&repo, "refs/t/x", &b).unwrap(), "conflicting value refused");
    }

    #[test]
    fn delete_refs_is_atomic_and_reports_failure() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = bare(tmp.path());
        let a = blob(&repo, "a");
        set_ref(&repo, "refs/t/one", &a).unwrap();
        set_ref(&repo, "refs/t/two", &a).unwrap();

        // Block one deletion with a stale lock file; the whole batch must
        // fail and leave BOTH refs in place, rather than half-deleting.
        std::fs::create_dir_all(repo.join("refs/t")).ok();
        std::fs::write(repo.join("refs/t/two.lock"), b"").unwrap();
        let err = delete_refs(
            &repo,
            &["refs/t/one".to_string(), "refs/t/two".to_string()],
        )
        .unwrap_err();
        assert!(format!("{err}").contains("refs/t/two"), "names the blocked ref: {err}");

        std::fs::remove_file(repo.join("refs/t/two.lock")).unwrap();
        for r in ["refs/t/one", "refs/t/two"] {
            let out = Command::new("git")
                .args(["rev-parse", "--verify", "--quiet", r])
                .current_dir(&repo)
                .output()
                .unwrap();
            assert!(out.status.success(), "{r} must survive a failed batch");
        }
    }

    #[test]
    fn delete_refs_removes_every_ref_in_one_batch() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = bare(tmp.path());
        let a = blob(&repo, "a");
        set_ref(&repo, "refs/t/one", &a).unwrap();
        set_ref(&repo, "refs/t/two", &a).unwrap();
        delete_refs(&repo, &["refs/t/one".to_string(), "refs/t/two".to_string()]).unwrap();
        let out = Command::new("git")
            .args(["for-each-ref", "--format=%(refname)", "refs/t/"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(out.stdout.is_empty(), "all refs gone");
    }
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `cargo test --lib reftxn 2>&1 | head -20`
Expected: FAIL — `cannot find function create_ref`.

- [ ] **Step 3: Implement the module**

Prepend to `src/reftxn.rs`:

```rust
//! Ref mutations as git transactions.
//!
//! `git update-ref --stdin` applies a whole batch atomically and supports
//! compare-and-swap, so concurrent writers serialize on git's own per-ref
//! locking: a loser fails cleanly instead of overwriting, and a partial
//! batch is impossible. That is the coordination mechanism for every ref
//! write here; the pool's `flock` covers only the clone-slot directory,
//! which is not expressible as a ref operation.

use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};

/// Apply one `update-ref --stdin` transaction. `stdin` is NUL-terminated
/// command text. Returns the command's stderr on failure.
fn run_txn(dir: &Path, stdin: String) -> io::Result<Result<(), String>> {
    let mut child = Command::new("git")
        .args(["update-ref", "--stdin", "-z"])
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.as_mut().expect("piped").write_all(stdin.as_bytes())?;
    let out = child.wait_with_output()?;
    if out.status.success() {
        Ok(Ok(()))
    } else {
        Ok(Err(String::from_utf8_lossy(&out.stderr).trim().to_string()))
    }
}

/// Create `refname` at `sha` only if it does not already exist.
///
/// `Ok(true)` when the ref now reads `sha` — whether this call created it
/// or it already pointed there. `Ok(false)` when another writer holds it
/// at a different value; the caller re-reads rather than overwriting.
pub(crate) fn create_ref(dir: &Path, refname: &str, sha: &str) -> io::Result<bool> {
    // Zero old-value means "must not exist"; git rejects the transaction
    // if it does, which is the compare-and-swap.
    let zero = "0".repeat(40);
    let stdin = format!("update\0{refname}\0{sha}\0{zero}\0");
    match run_txn(dir, stdin)? {
        Ok(()) => Ok(true),
        Err(_) => {
            // Already exists: held at our value is success, anything else
            // is a genuine conflict.
            let out = Command::new("git")
                .args(["rev-parse", "--verify", "--quiet", &format!("{refname}^{{}}")])
                .current_dir(dir)
                .output()?;
            let current = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Ok(current == sha)
        }
    }
}

/// Point `refname` at `sha` regardless of its current value.
pub(crate) fn set_ref(dir: &Path, refname: &str, sha: &str) -> io::Result<()> {
    let stdin = format!("update\0{refname}\0{sha}\0\0");
    match run_txn(dir, stdin)? {
        Ok(()) => Ok(()),
        Err(stderr) => Err(io::Error::other(format!(
            "update-ref {refname} -> {sha} failed: {stderr}"
        ))),
    }
}

/// Delete every ref in one transaction: all of them go, or none do and
/// the error names what blocked it. Deleting an already-absent ref is not
/// an error.
pub(crate) fn delete_refs(dir: &Path, refnames: &[String]) -> io::Result<()> {
    if refnames.is_empty() {
        return Ok(());
    }
    let mut stdin = String::new();
    for r in refnames {
        // Empty old-value: delete whatever it points at, tolerating absence.
        stdin.push_str(&format!("delete\0{r}\0\0"));
    }
    match run_txn(dir, stdin)? {
        Ok(()) => Ok(()),
        Err(stderr) => Err(io::Error::other(format!(
            "deleting {} ref(s) failed, none were removed: {stderr}",
            refnames.len()
        ))),
    }
}
```

Add `mod reftxn;` to `src/lib.rs`.

- [ ] **Step 4: Run to verify it passes**

Run: `cargo test --lib reftxn`
Expected: PASS, 3 tests. If `delete_refs`'s atomicity test fails because git removed one ref before hitting the lock, the git version does not prepare the whole batch first — in that case keep the test and change `delete_refs` to pre-check each ref's lock file, failing before issuing any delete.

- [ ] **Step 5: Commit**

```bash
cargo fmt --all
git add src/reftxn.rs src/lib.rs
git commit -m "feat: apply ref mutations as git transactions"
```

---

### Task 4: Move retained refs onto the encoded namespace

**Files:**
- Modify: `src/lib.rs` — `retain_commits` (3066), `drop_retained_refs` (3205), `record_merged` (3297), `retain_borrowed` (3387), `retain_reachable_in_namespace`; delete `MERGED_NAMESPACE`
- Test: `tests/unified_read_view.rs`

**Interfaces:**
- Consumes: `refname::{wip_ref, wip_prefix, merged_ref, MERGED_PREFIX}`, `reftxn::{set_ref, delete_refs}` from Tasks 2-3.
- Produces: unchanged public signatures; `drop_retained` now returns `Err` on partial failure.

- [ ] **Step 1: Write the failing regression tests**

Append to `tests/unified_read_view.rs`:

```rust
#[test]
fn a_nested_namespace_cannot_collide_with_the_merged_ledger() {
    let (up, _g) = upstream_with_main();
    let tmp = tempfile::tempdir().unwrap();
    let repo = clone_pool::Pool::open(tmp.path()).repo("r");
    let base = repo.init(&up, "main").unwrap();

    // A namespace that names the ledger prefix and a sha under it must
    // coexist with that sha's own ledger entry.
    repo.record_merged(&base).unwrap();
    assert!(repo
        .retain_borrowed(&format!("merged/{}", base.as_str()), &base)
        .is_ok());
    repo.record_merged(&base).unwrap();
    assert_eq!(repo.reachable(&base).unwrap(), clone_pool::Reachable::Held);
}

#[test]
fn dropping_a_namespace_reports_failure_instead_of_half_deleting() {
    let (up, _g) = upstream_with_main();
    let tmp = tempfile::tempdir().unwrap();
    let repo = clone_pool::Pool::open(tmp.path()).repo("r");
    let base = repo.init(&up, "main").unwrap();
    repo.retain_borrowed("job/a", &base).unwrap();
    repo.retain_borrowed("job/b", &base).unwrap();

    // Block one ref's deletion; the drop must fail and keep both.
    let mirror = repo.source_path();
    let blocked = mirror.join(format!(
        "refs/retained/wip/job,/b,/{}.lock",
        base.as_str()
    ));
    std::fs::create_dir_all(blocked.parent().unwrap()).unwrap();
    std::fs::write(&blocked, b"").unwrap();

    let err = repo.drop_retained("job").unwrap_err();
    assert!(format!("{err}").contains("none were removed"), "{err}");
    std::fs::remove_file(&blocked).unwrap();
    assert_eq!(repo.reachable(&base).unwrap(), clone_pool::Reachable::Held);
}
```

- [ ] **Step 2: Run to verify they fail**

Run: `mkdir -p /tmp/empty-hooks && GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/tmp/empty-hooks cargo test --test unified_read_view`
Expected: FAIL — the collision test errors on the git directory/file conflict; the drop test gets `Ok(())` instead of an error.

- [ ] **Step 3: Re-point every ref path at the encoded namespace**

In `retain_commits` (3137 and 3165), `retain_borrowed` (3397), `record_merged` (3362), and `retain_reachable_in_namespace` (4570), replace each hand-built `format!("refs/retained/{namespace}/{sha}")` with `refname::wip_ref(namespace, sha)?` and each `format!("refs/retained/{namespace}/")` with `refname::wip_prefix(namespace)?`; replace the two `refs/retained/{MERGED_NAMESPACE}` sites with `refname::merged_ref(sha)` and `refname::MERGED_PREFIX`. Delete `pub const MERGED_NAMESPACE`.

- [ ] **Step 4: Make the namespace drop transactional**

Replace the body of `drop_retained_refs` from the `MERGED_NAMESPACE` guard (3214) through the delete loop (3273) with:

```rust
    // A caller namespace encodes under `refs/retained/wip/`, so it can
    // never name a ledger entry and needs no reserved-word guard. An
    // empty or malformed namespace is refused by the encoder.
    let prefix = refname::wip_prefix(namespace)?;
    let retain_repo = source_repo(repo_dir);
    if !retain_repo.exists() {
        return Ok(());
    }

    let out = Command::new("git")
        .args(["for-each-ref", "--format=%(refname)", &prefix])
        .current_dir(&retain_repo)
        .output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "git for-each-ref {:?} failed: {}",
            retain_repo,
            String::from_utf8_lossy(&out.stderr)
        )));
    }
    let refs: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    reftxn::delete_refs(&retain_repo, &refs)
```

Delete the now-unused `PoolLock::acquire_retain` call from this function.

- [ ] **Step 5: Run the suite**

Run: `GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/tmp/empty-hooks cargo test`
Expected: PASS. Existing assertions naming `refs/retained/pr-1/<sha>` must be updated to `refs/retained/wip/pr-1,/<sha>`.

- [ ] **Step 6: Fix the rustdoc that the code now matches**

`src/lib.rs:96-112` already claims `refs/retained/wip/**`; verify it now reads true and update `retain_commits`' docstring, which states refs are written to `refs/retained/<namespace>/<sha>` and that `drop_retained_refs` cleans them "atomically" — the first is now the encoded path and the second is now actually true.

- [ ] **Step 7: Commit**

```bash
cargo fmt --all
git add -A src/ tests/
git commit -m "fix: scope retained refs under an encoded wip namespace"
```

---

### Task 5: Fetch-only ingestion with a completeness check

**Files:**
- Modify: `src/lib.rs` — `retain_commits` push block (3154-3185), `build_mirror` (1091) to drop `receive.shallowUpdate`, and the second `receive.shallowUpdate` site
- Test: `tests/unified_read_view.rs`

**Interfaces:**
- Consumes: Task 4's encoded ref paths.
- Produces: `fn import_sha(mirror: &Path, source: &Path, sha: &str) -> io::Result<()>` — deepens `source` if shallow, then fetches `sha` into `mirror`.

- [ ] **Step 1: Write the failing regression test**

```rust
#[test]
fn retaining_from_a_shallow_clone_leaves_the_mirror_complete() {
    let (up, _g) = upstream_with_main();
    let tmp = tempfile::tempdir().unwrap();
    let repo = clone_pool::Pool::open(tmp.path()).repo("r");
    repo.init(&up, "main").unwrap();

    // A caller's shallow clone with a commit the mirror has not seen.
    let shallow = tmp.path().join("shallow");
    std::process::Command::new("git")
        .args(["clone", "--depth", "1", &up])
        .arg(&shallow)
        .output()
        .unwrap();
    std::fs::write(shallow.join("f"), "x").unwrap();
    for args in [vec!["add", "-A"], vec!["commit", "-m", "wip"]] {
        std::process::Command::new("git").args(&args).current_dir(&shallow).output().unwrap();
    }
    let sha = clone_pool::Sha::new(
        String::from_utf8_lossy(
            &std::process::Command::new("git")
                .args(["rev-parse", "HEAD"])
                .current_dir(&shallow)
                .output()
                .unwrap()
                .stdout,
        )
        .trim(),
    );

    repo.retain_commits(&shallow, "job", &[sha.clone()]).unwrap();

    // The mirror must not have become shallow, and the retained commit's
    // ancestry must be walkable in it.
    let mirror = repo.source_path();
    assert!(!mirror.join("shallow").exists(), "mirror must stay complete");
    let walk = std::process::Command::new("git")
        .args(["rev-list", "--count", sha.as_str()])
        .current_dir(&mirror)
        .output()
        .unwrap();
    assert!(walk.status.success(), "ancestry walkable: {:?}", walk);
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/tmp/empty-hooks cargo test --test unified_read_view shallow`
Expected: FAIL — a `shallow` file appears in the mirror, or the `rev-list` walk fails at the grafted boundary.

- [ ] **Step 3: Add the import helper**

```rust
/// Bring `sha` and its full ancestry from `source` into `mirror`.
///
/// The mirror is a fetch target only. Fetching (rather than accepting a
/// push) keeps the mirror's completeness a property this side controls:
/// a shallow source is deepened first, so the mirror never takes on a
/// shallow boundary and a retained commit's history stays walkable.
fn import_sha(mirror: &Path, source: &Path, sha: &str) -> io::Result<()> {
    if source.join(".git/shallow").exists() || source.join("shallow").exists() {
        // Deepen in place; the caller never has to run git themselves.
        run_git(source, &["fetch", "--unshallow", "--no-tags", "origin"])
            .map_err(|e| io::Error::other(format!("deepening {source:?} failed: {e}")))?;
    }
    let source_str = source
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 source path"))?;
    run_git(
        mirror,
        &["fetch", "--no-tags", "--no-write-fetch-head", source_str, sha],
    )
    .map_err(|e| io::Error::other(format!("importing {sha} from {source:?} failed: {e}")))
}
```

- [ ] **Step 4: Replace the push with the import**

In `retain_commits`, replace the `git push` block (3160-3185) with:

```rust
        import_sha(&retain_repo, clone_dir, sha_str)?;
        reftxn::set_ref(&retain_repo, &refname::wip_ref(namespace, sha_str)?, sha_str)?;
```

Delete `receive.shallowUpdate` from `build_mirror` and the other config site — nothing pushes into the mirror, so there is no shallow update to accept.

- [ ] **Step 5: Run the suite**

Run: `GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/tmp/empty-hooks cargo test`
Expected: PASS.

- [ ] **Step 6: Commit**

```bash
cargo fmt --all
git add -A src/ tests/
git commit -m "fix: import retained objects by fetch from a complete source"
```

---

### Task 6: Narrow `reachable` and stop swallowing probe failures

**Files:**
- Modify: `src/lib.rs` — `ref_reachable` (727), `ref_reachable_under` (753), `RepoPool::reachable`
- Test: `tests/unified_read_view.rs`

**Interfaces:**
- Consumes: `refname::{WIP_PREFIX, MERGED_PREFIX}`.
- Produces: `fn ref_exists_for(dir: &Path, sha: &str, prefix: &str) -> io::Result<bool>` — exact-sha ref lookup under `prefix`; `Err` on any failure that is not a clean miss. `ref_reachable`/`ref_reachable_under` are deleted.

- [ ] **Step 1: Write the failing regression test**

```rust
#[test]
fn a_failed_probe_is_an_error_not_a_verdict_of_not_held() {
    let (up, _g) = upstream_with_main();
    let tmp = tempfile::tempdir().unwrap();
    let repo = clone_pool::Pool::open(tmp.path()).repo("r");
    let base = repo.init(&up, "main").unwrap();
    repo.record_merged(&base).unwrap();
    assert_eq!(repo.reachable(&base).unwrap(), clone_pool::Reachable::Held);

    // Corrupt the mirror's config so git cannot run there at all. A
    // probe that cannot answer must not report "not held" — that verdict
    // is indistinguishable from a permanent miss to a caller deciding
    // whether work was lost.
    std::fs::write(repo.source_path().join("config"), "[core\nbroken").unwrap();
    assert!(repo.reachable(&base).is_err(), "probe failure must surface");
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/tmp/empty-hooks cargo test --test unified_read_view failed_probe`
Expected: FAIL — returns `Ok(NotHeld)`.

- [ ] **Step 3: Replace both helpers with an exact lookup**

Delete `ref_reachable` and `ref_reachable_under`, and add:

```rust
/// Whether a ref under `prefix` points directly at `sha`.
///
/// Retention is recorded by a ref *at* the sha, so this is the question
/// retention can answer: it is a bounded ref lookup rather than a history
/// walk over every ref, and its cost does not grow with the ledger.
///
/// Only a clean miss is `Ok(false)`. A probe that could not run — bad
/// config, unreadable repo, a killed subprocess — returns `Err`, because
/// "we could not tell" must stay distinguishable from "it is gone".
fn ref_exists_for(dir: &Path, sha: &str, prefix: &str) -> io::Result<bool> {
    let output = Command::new("git")
        .args(["for-each-ref", "--format=%(objectname)", prefix])
        .current_dir(dir)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git for-each-ref {prefix} in {dir:?} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout)
        .lines()
        .any(|l| l.trim() == sha))
}
```

Rewrite `RepoPool::reachable` to consult both prefixes:

```rust
    pub fn reachable(&self, sha: &Sha) -> Result<Reachable, CloneError> {
        let mirror = source_repo(&self.root);
        for prefix in [refname::MERGED_PREFIX, refname::WIP_PREFIX] {
            if ref_exists_for(&mirror, sha.as_str(), prefix)? {
                return Ok(Reachable::Held);
            }
        }
        Ok(Reachable::NotHeld)
    }
```

Update `retain_reachable_in_namespace` to call `ref_exists_for` with `refname::wip_prefix(namespace)?`.

- [ ] **Step 4: Run the suite**

Run: `GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/tmp/empty-hooks cargo test`
Expected: PASS. `reachable_tracks_ref_anchoring_not_object_presence` may need its assertions changed: a sha reachable only as an *ancestor* of a retained ref is now `NotHeld`, which is the intended narrowing.

- [ ] **Step 5: Update the contract docs**

In `README.md`, the library-surface bullet reads "`reachable(sha)` — classify a sha as durably held (reachable from some ref) vs not". Replace the parenthetical with "a ref points directly at it". Update `Reachable`'s rustdoc the same way.

- [ ] **Step 6: Commit**

```bash
cargo fmt --all
git add -A src/ tests/ README.md
git commit -m "fix: reachable answers exact retention and surfaces probe failures"
```

---

### Task 7: A read view holds its own retention lease

**Files:**
- Modify: `src/lib.rs` — `read_worktree` (1507), `RepoPool::remove_read_view`, `RepoPool::prune_read_views`
- Test: `tests/unified_read_view.rs`

**Interfaces:**
- Consumes: `refname::wip_ref`, `reftxn::{set_ref, delete_refs}`.
- Produces: read views anchor under namespace `readview/<owner_key>`; releasing one drops that namespace's refs.

- [ ] **Step 1: Write the failing regression test**

```rust
#[test]
fn an_open_read_view_keeps_its_checkout_alive_through_gc() {
    let (up, _g) = upstream_with_main();
    let tmp = tempfile::tempdir().unwrap();
    let repo = clone_pool::Pool::open(tmp.path()).repo("r");
    let base = repo.init(&up, "main").unwrap();
    repo.retain_borrowed("producer", &base).unwrap();
    let view = repo.read_worktree("main", "mgr").unwrap();

    // The producer tears down; only the view's own lease should keep the
    // commit alive.
    repo.drop_retained("producer").unwrap();
    let mirror = repo.source_path();
    std::process::Command::new("git")
        .args(["gc", "--prune=now", "--aggressive"])
        .current_dir(&mirror)
        .output()
        .unwrap();

    let show = std::process::Command::new("git")
        .args(["show", "--oneline", "-s", base.as_str()])
        .current_dir(&view)
        .output()
        .unwrap();
    assert!(show.status.success(), "view can still read its commit: {show:?}");
}
```

- [ ] **Step 2: Run to verify it fails**

Run: `GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/tmp/empty-hooks cargo test --test unified_read_view read_view_keeps`
Expected: FAIL — `git show` reports a bad object after gc.

- [ ] **Step 3: Take the lease when the view is built**

In `read_worktree`, after the checkout sha is resolved and before returning, anchor it:

```rust
    // A read view is a reader's claim on the commit it checked out, so it
    // takes the same kind of retaining ref any other owner takes. Holding
    // the view and keeping its objects are then one fact rather than two
    // that can drift apart.
    let lease = refname::wip_ref(&format!("readview/{owner_key}"), &sha)?;
    reftxn::set_ref(&source, &lease, &sha)?;
```

- [ ] **Step 4: Release the lease when the view goes**

In `remove_read_view`, after removing the worktree, drop that owner's namespace:

```rust
        drop_retained_refs(&self.root, &format!("readview/{owner_key}"))?;
```

In `prune_read_views`, do the same for every owner whose worktree was pruned.

- [ ] **Step 5: Run the suite**

Run: `GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/tmp/empty-hooks cargo test`
Expected: PASS.

- [ ] **Step 6: Update the read-view docs**

`RepoPool::read_worktree`'s rustdoc says to "Pair with [`Self::reachable`] to classify a specific sha as durably held vs not before instructing an agent to read it." That pairing is no longer how a view stays valid — replace it with a sentence stating the view anchors its own checkout, and that a reader needing a *different* sha to survive takes its own `retain_borrowed`.

- [ ] **Step 7: Commit**

```bash
cargo fmt --all
git add -A src/ tests/
git commit -m "fix: a read view anchors the commit it checked out"
```

---

### Task 8: Resolve branches by OID instead of through FETCH_HEAD

**Files:**
- Modify: `src/lib.rs` — `ensure_branch` (1040)
- Test: `tests/acquire_symbolic_ref.rs`

**Interfaces:**
- Consumes: `reftxn::create_ref`.
- Produces: `ensure_branch` unchanged in signature; no longer reads `FETCH_HEAD` or takes a lock across network I/O.

- [ ] **Step 1: Write the failing regression test**

Append to `tests/acquire_symbolic_ref.rs`:

```rust
#[test]
fn concurrent_branch_init_never_points_a_branch_at_another_branch() {
    let (up, _g) = upstream_with_branches(&["topic-a", "topic-b"]);
    let tmp = tempfile::tempdir().unwrap();
    let repo = clone_pool::Pool::open(tmp.path()).repo("r");
    repo.init(&up, "main").unwrap();

    // Two writers initializing different branches must not hand each
    // other's commit to the wrong ref through shared fetch state.
    let (a, b) = std::thread::scope(|s| {
        let ra = &repo;
        let rb = &repo;
        let ta = s.spawn(move || ra.ensure_branch("topic-a").unwrap());
        let tb = s.spawn(move || rb.ensure_branch("topic-b").unwrap());
        (ta.join().unwrap(), tb.join().unwrap())
    });

    let expect = |br: &str| -> String {
        let out = std::process::Command::new("git")
            .args(["ls-remote", &up, &format!("refs/heads/{br}")])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .split_whitespace()
            .next()
            .unwrap()
            .to_string()
    };
    assert_eq!(a.as_str(), expect("topic-a"), "topic-a got its own commit");
    assert_eq!(b.as_str(), expect("topic-b"), "topic-b got its own commit");
}
```

If `upstream_with_branches` does not exist in that test file's helpers, add it beside the existing fixture builder, creating each named branch in the upstream bare repo.

- [ ] **Step 2: Run to verify it fails**

Run: `GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/tmp/empty-hooks cargo test --test acquire_symbolic_ref concurrent_branch_init`
Expected: FAIL intermittently — one branch resolves to the other's commit. Run it several times; the race needs interleaving.

- [ ] **Step 3: Resolve the OID first, then create the ref under CAS**

Replace `ensure_branch`'s body (1040-1071):

```rust
fn ensure_branch(repo_dir: &Path, branch: &str) -> Result<String, CloneError> {
    let source = source_repo(repo_dir);
    let check = Command::new("git")
        .args(["rev-parse", "--verify", branch])
        .current_dir(&source)
        .output()?;
    if check.status.success() {
        return resolve_commit(&source, branch);
    }

    // Resolve upstream to a concrete oid, then fetch that oid, then
    // create the ref at it. Nothing is carried between those steps in
    // repo-wide state, so two writers initializing different branches
    // cannot hand each other the wrong commit; the ref create is a
    // compare-and-swap, so a loser re-reads rather than overwrites.
    let oid = ls_remote_branch(&source, branch)?.ok_or_else(|| {
        CloneError::UnresolvableRef {
            refspec: branch.to_string(),
        }
    })?;
    fetch_sha_into(&source, "origin", &oid)?;
    if !reftxn::create_ref(&source, &format!("refs/heads/{branch}"), &oid)? {
        // Another writer created it first; its value is authoritative.
        return resolve_commit(&source, branch);
    }
    Ok(oid)
}
```

Use the existing `ls_remote_branch` helper; if its signature takes a URL rather than a repo dir, add a thin wrapper that reads `origin`'s URL from `source` first.

- [ ] **Step 4: Run the race test repeatedly**

Run: `for i in $(seq 20); do GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/tmp/empty-hooks cargo test --test acquire_symbolic_ref concurrent_branch_init -q || break; done`
Expected: 20 consecutive passes.

- [ ] **Step 5: Run the whole suite**

Run: `GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=core.hooksPath GIT_CONFIG_VALUE_0=/tmp/empty-hooks cargo test`
Expected: PASS.

- [ ] **Step 6: Update the staleness contract docs**

`ensure_branch`'s rustdoc describes fetching only when the branch is missing locally and returning a possibly-stale sha. That remains true and is now the whole contract — remove any wording implying `FETCH_HEAD` participates. Check `RepoPool::resolve`'s "Staleness contract" paragraph still reads true.

- [ ] **Step 7: Commit**

```bash
cargo fmt --all
git add -A src/ tests/
git commit -m "fix: resolve a branch to an oid before creating its ref"
```

---

## Self-Review

**Spec coverage.** Spec §1 namespace encoding → Tasks 2, 4. §2 ref transactions → Tasks 3, 4 (and the lock removal in Task 4 Step 4). §3 fetch-only ingestion → Task 5. §4 reachable/lease split → Tasks 6, 7. §5 symbolic refs upstream → Task 8. §6 legacy removal → Task 1. Six reproduced bugs → Task 4 (collision, partial drop), Task 5 (shallow), Task 6 (probe failure), Task 7 (read view), Task 8 (FETCH_HEAD race).

**Known gap, deliberately deferred.** Spec §5 also says the mirror's local branches must never answer "what does `main` point to now". Task 8 fixes `ensure_branch`'s race but leaves `RepoPool::resolve`'s documented local-first behavior intact, since changing it alters allocation semantics for every caller. If `allocate(.., "main")` must always see the current upstream tip, that is a further task; flag it at Task 8 review rather than silently widening scope.

**Type consistency.** `wip_ref`/`wip_prefix`/`merged_ref` return `Result<String, io::Error>` (except `merged_ref`, infallible) and are used as such in Tasks 4-7. `create_ref` returns `io::Result<bool>`; Task 8 treats `false` as "someone else won". `delete_refs` takes `&[String]`; Task 4 builds a `Vec<String>`. `ref_exists_for` replaces both deleted `ref_reachable*` helpers and every former caller is updated in Task 6.
