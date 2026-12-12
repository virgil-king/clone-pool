//! Stage retained work and manage mirror refs. Import before locking,
//! serialize namespace updates with drops, and keep the merge ledger independent.

use std::io;
use std::path::Path;

use tracing::{debug, warn};

use crate::{
    canonicalize_commit, ensure_source_complete, fetch_sha_into, git_output, has_commit,
    import_sha, list_refs, refname, reftxn, run_git, source_repo, template_origin_url, CloneError,
    PoolLock, Sha,
};

/// Bring every ref retained under `namespace` (nested namespaces included)
/// from the mirror into the clone at `dest`, under the same ref names, and
/// return how many such refs the clone then holds.
///
/// One `fetch --prune` with a glob refspec over the namespace's ref prefix
/// ([`refname::wip_prefix`]): commits retained since an earlier call arrive,
/// and refs dropped since go. The encoded prefix ends in `,/`, so a sibling
/// namespace that only shares a name prefix (`proj2` beside `proj`) is never
/// matched. The fetch writes no `FETCH_HEAD`, does not recurse into
/// submodules, and lands objects in the clone only — the mirror is read,
/// never written. The refs live under `refs/retained/**`, which [`crate::sanitize_clone`]
/// and [`crate::reuse_at`] strip, so they never reach the clone's next user or
/// outlive the commit it is moved off. It takes no lock: a retain or drop
/// running at the same moment may be only partly visible, and the next call
/// catches up.
pub(super) fn stage_retained_namespace(
    repo_dir: &Path,
    dest: &Path,
    namespace: &str,
) -> io::Result<usize> {
    let prefix = refname::wip_prefix(namespace)?;
    let mirror = source_repo(repo_dir);
    if !mirror.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("the pool's mirror {} does not exist", mirror.display()),
        ));
    }
    let mirror_str = mirror
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 mirror path"))?;
    let refspec = format!("+{prefix}*:{prefix}*");
    run_git(
        dest,
        &[
            "fetch",
            "--no-tags",
            "--no-write-fetch-head",
            "--recurse-submodules=no",
            "--prune",
            mirror_str,
            &refspec,
        ],
    )?;
    let listed = git_output(dest, &["for-each-ref", "--format=%(refname)", &prefix])?;
    Ok(listed.lines().filter(|line| !line.is_empty()).count())
}

/// Fetch `commit` from the retain repo directly into `dest` if the
/// retain repo holds it.
///
/// Explicit staging writes `FETCH_HEAD` without creating retained refs
/// in the clone. Returns false if the mirror or the commit is absent.
pub(super) fn try_fetch_retain_only_commit_into(
    repo_dir: &Path,
    dest: &Path,
    commit: &str,
) -> io::Result<bool> {
    debug!(
        target: "clone_pool::retain_fetch",
        commit = %commit,
        "try_fetch_retain_only: entry"
    );
    let retain_repo = source_repo(repo_dir);
    if !retain_repo.exists() {
        debug!(
            target: "clone_pool::retain_fetch",
            retain_repo = %retain_repo.display(),
            "try_fetch_retain_only: retain repo absent; returning false"
        );
        debug!(
            target: "clone_pool::retain_fetch",
            success = false,
            "try_fetch_retain_only: completed"
        );
        return Ok(false);
    }
    debug!(
        target: "clone_pool::retain_fetch",
        "try_fetch_retain_only: retain repo exists; checking has_commit"
    );
    if !has_commit(&retain_repo, commit)? {
        debug!(
            target: "clone_pool::retain_fetch",
            commit = %commit,
            "try_fetch_retain_only: retain repo lacks commit; returning false"
        );
        debug!(
            target: "clone_pool::retain_fetch",
            success = false,
            "try_fetch_retain_only: completed"
        );
        return Ok(false);
    }
    // `commit` may be an abbreviation — `has_commit`'s `cat-file -e` resolves
    // those against the whole object database, but `git fetch`'s "want" line
    // requires a *complete* object id (a fetch by abbreviation fails outright
    // with "couldn't find remote ref"). Resolve to the full sha the retain
    // repo already has before fetching.
    let full_sha = canonicalize_commit(&retain_repo, commit)?;
    let retain_repo_str = retain_repo
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 retain-repo path"))?;
    debug!(
        target: "clone_pool::retain_fetch",
        commit = %commit,
        full_sha = %full_sha,
        retain_repo = %retain_repo.display(),
        "try_fetch_retain_only: fetching commit from retain into dest"
    );
    if let Err(e) = run_git(dest, &["fetch", "--no-tags", retain_repo_str, &full_sha]) {
        warn!(
            target: "clone_pool::retain_fetch",
            commit = %commit,
            error = %e,
            "try_fetch_retain_only: git fetch failed"
        );
        return Err(e);
    }
    debug!(
        target: "clone_pool::retain_fetch",
        success = true,
        "try_fetch_retain_only: completed"
    );
    Ok(true)
}

/// Retain a list of commit SHAs in the pool's mirror.
///
/// A sha not yet present in the mirror is fetched from `clone_dir` (see
/// [`import_sha`]), deepening `clone_dir` first if it is shallow (see
/// [`ensure_source_complete`]) — so the mirror's completeness never
/// depends on how `clone_dir` was obtained — and is then anchored under
/// the encoded `namespace`'s ref path (see [`refname::wip_ref`]) so the
/// objects survive the clone being released back to the pool. Future
/// iterations can recover these commits via [`crate::allocate_from`], which checks
/// the retained refs before falling back to a template clone.
///
/// `namespace` scopes the retained refs, e.g. `"pr-3"`. This allows
/// [`drop_retained_refs`] to clean up all refs for a given job atomically.
///
/// SHAs that are already present in the retain repo are skipped
/// (idempotent) — including the deepen: a replay where every requested
/// sha is already retained never touches `clone_dir`'s network state, even
/// if `clone_dir` is shallow. If a SHA does not exist in `clone_dir`, it is
/// silently skipped rather than failing — this prevents a stale retain
/// list from breaking the release path.
///
/// Errors with [`io::ErrorKind::NotFound`] if the pool's mirror does not
/// exist yet — this never lazily builds one, since a mirror it fabricated
/// would lack the `origin` remote and `gc.auto=0` that [`crate::RepoPool::init`]
/// sets up.
pub(super) fn retain_commits(
    clone_dir: &Path,
    repo_dir: &Path,
    namespace: &str,
    retain_shas: &[Sha],
) -> io::Result<()> {
    if retain_shas.is_empty() {
        return Ok(());
    }

    // Validate the namespace once, up front — before any network I/O or
    // object import runs — and keep the encoded prefix so the per-item
    // ref paths below (`{wip_prefix}{sha}`) don't re-validate. Deferring
    // this to the per-item ref-path construction would let it run only
    // after `ensure_source_complete` may run a full deepen fetch and
    // after `import_sha` has already landed objects into the retain
    // repo, so an illegal namespace would fail after that work, leaving
    // unanchored objects behind and the call partially applied.
    let wip_prefix = refname::wip_prefix(namespace)?;

    // Retained WIP refs land in the pool's mirror, built by
    // `RepoPool::init`. The mirror carries the `origin` remote a later
    // `init` call's `ensure_branch` needs and the `gc.auto=0` the pool
    // relies on; a lazily `git init
    // --bare`'d stand-in would have neither, and would then permanently
    // wedge the pool (a later `init` would see the mirror already
    // present and skip straight to `ensure_branch`, which fails forever
    // against a repo with no `origin`). So this fails loudly instead of
    // fabricating one.
    let retain_repo = source_repo(repo_dir);
    if !retain_repo.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "retain_commits: pool at {} is not initialized; call \
                 RepoPool::init first",
                repo_dir.display()
            ),
        ));
    }

    // Classify every requested sha *once*, before taking any lock or
    // touching the network, and drive both the deepen decision and the
    // import loop below from this single classification — probing twice
    // (once here, once in the loop) would risk the two disagreeing about
    // what needs importing.
    enum Retention<'a> {
        /// Already anchored by *some* namespace in the mirror. Still
        /// needs this call's own ref written (see the loop below); no
        /// object transfer needed.
        AlreadyPresent(&'a Sha),
        /// Present in `clone_dir` but not yet in the mirror: needs an
        /// object transfer, then a ref.
        NeedsImport(&'a Sha),
        /// Absent from `clone_dir` too — a stale retain list entry.
        /// Silently skipped (no ref, no import) so a stale list never
        /// fails the release path.
        SkipAbsent,
    }
    let mut plan = Vec::with_capacity(retain_shas.len());
    for sha in retain_shas {
        let sha_str = sha.as_str();
        if has_commit(&retain_repo, sha_str).unwrap_or(false) {
            plan.push(Retention::AlreadyPresent(sha));
            continue;
        }
        // We use `?` here (rather than `.unwrap_or(false)` as above)
        // because the retention contract requires that a transient probe
        // failure against `clone_dir` surfaces: collapsing a fork/exec
        // error or a "not a git repo" outcome into "absent" would
        // silently skip retaining a SHA that may then be GC'd before the
        // next call. Genuine absence (exit 1) still returns `Ok(false)`.
        if has_commit(clone_dir, sha_str)? {
            plan.push(Retention::NeedsImport(sha));
        } else {
            plan.push(Retention::SkipAbsent);
        }
    }

    // Resolve the network side before taking any lock, and only when an
    // import actually needs it: deepening a shallow `clone_dir` fetches
    // from its own `origin`, which may be a real remote, so a replay
    // where every requested sha is already retained — the common
    // idempotent case — stays a no-op instead of paying for (or failing
    // on) a deepen nothing needs.
    if plan.iter().any(|p| matches!(p, Retention::NeedsImport(_))) {
        ensure_source_complete(clone_dir)?;
    }

    // Land and verify every sha's history before anchoring any, with no
    // lock held: fetching objects and walking them write no ref, so they
    // need no ordering against other retain-namespace operations, and
    // holding the lock across them would stall every one of those. Each
    // fetch is
    // from the now-complete *local* `clone_dir` into the *local* mirror.
    //
    // An already-present sha needs no import: every object in the mirror
    // arrived with its whole history (see `import_sha`'s quarantine), so
    // presence means complete. A failure here (transport, disk, corruption, or an undeepenable
    // shallow source surfaced earlier by `ensure_source_complete`) surfaces
    // as `Err` rather than silently dropping a commit the caller asked to
    // retain — if `retain_commits` succeeds, the listed present commits are
    // archived.
    let mut anchor = Vec::with_capacity(plan.len());
    for item in &plan {
        match item {
            Retention::SkipAbsent => {}
            Retention::AlreadyPresent(sha) => anchor.push(*sha),
            Retention::NeedsImport(sha) => {
                import_sha(&retain_repo, clone_dir, sha.as_str())?;
                anchor.push(*sha);
            }
        }
    }

    // Anchor each sha under THIS namespace, even one some other namespace
    // already holds: that owner is free to drop its own, so without a ref of
    // its own the caller would believe it holds a commit another teardown
    // can reclaim. `update-ref` to the same value is a no-op, so this stays
    // idempotent. The retain lock orders these writes against a concurrent
    // drop of the namespace.
    let _lock = PoolLock::acquire_retain(repo_dir)?;
    for sha in anchor {
        let sha_str = sha.as_str();
        reftxn::set_ref(&retain_repo, &format!("{wip_prefix}{sha_str}"), sha_str)?;
    }

    Ok(())
}

/// Remove all retained refs under the encoded `namespace` from the pool's
/// mirror, in one atomic transaction: every ref goes, or none do.
///
/// Callers drop a namespace when the work it held is finished, so retained
/// refs do not accumulate across jobs; the objects themselves stay until a
/// garbage collection.
///
/// The function is idempotent: if no refs exist for the given namespace (or
/// if the mirror doesn't exist at all), it returns `Ok(())` without error.
pub(super) fn drop_retained_refs(repo_dir: &Path, namespace: &str) -> io::Result<()> {
    // A caller namespace encodes under `refs/retained/wip/`, so it can
    // never name a ledger entry and needs no reserved-word guard against
    // `refs/retained/merged/**`. An empty or malformed namespace is
    // refused by the encoder.
    let prefix = refname::wip_prefix(namespace)?;
    let retain_repo = source_repo(repo_dir);
    if !retain_repo.exists() {
        return Ok(());
    }

    // Serialize against concurrent retain_commits / drop_retained_refs so
    // the enumerate-then-delete pass can't race a concurrent ref add: the
    // delete transaction is atomic over the refs it's given, but it can't
    // know about a ref added to this namespace after for-each-ref already
    // ran, so without the lock that ref would survive the drop.
    let _lock = PoolLock::acquire_retain(repo_dir)?;

    let refs = list_refs(&retain_repo, "%(refname)", &prefix)?;
    reftxn::delete_refs(&retain_repo, &refs)
}

/// Record `sha` in the durable merged-sha ledger:
/// `refs/retained/merged/<sha>` in the mirror. The **write-through
/// record** of a merge result — written on every successful merge and
/// never auto-dropped, so a merged sha stays readable long after the
/// job that produced it is gone. (Job WIP namespaces are still dropped at
/// teardown; only `merged/` persists.)
///
/// Idempotent: re-recording an already-ledgered sha is a no-op, so a
/// caller that crashes between merging and recording, and records again
/// on retry, is harmless.
///
/// **Fetch-if-absent.** A merge oid created by a backend the pool
/// never saw — GitHub's merge commit being the motivating case — is not
/// yet in the mirror. When `sha` is absent, this sha-direct fetches it
/// from origin before writing the ref. If it still can't be landed (not
/// reachable upstream, offline), the call fails **loudly** rather than
/// writing a dangling ledger ref a reader would later hit as
/// `bad object`.
pub(super) fn record_merged(
    repo_dir: &Path,
    sha: &str,
    upstream: Option<&str>,
) -> Result<(), CloneError> {
    let target = source_repo(repo_dir);

    // The mirror is `RepoPool::init`'s responsibility: it carries the
    // `origin` remote the fetch-if-absent step below needs and the
    // `gc.auto=0` the pool relies on. A
    // lazily `git init --bare`'d stand-in would have neither, and would
    // then permanently wedge the pool — a later `init` would see the
    // mirror already present and skip straight to `ensure_branch`,
    // which fails forever against a repo with no `origin`. So this
    // fails loudly instead of fabricating one.
    if !target.exists() {
        return Err(CloneError::Other(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "record_merged: pool at {} is not initialized; call \
                 RepoPool::init first",
                repo_dir.display()
            ),
        )));
    }

    // Fetch-if-absent. Git's object DB tolerates a concurrent retain
    // writer, and the ancestry-free sha-direct fetch can't perturb another
    // caller's refs.
    // Probe with `unwrap_or(false)`: a probe error (e.g. `cat-file -e` on a
    // malformed object name) is treated as "not confirmed present", so we
    // fall through to the fetch attempt rather than propagating a retryable
    // `Other`. The object's real presence is re-confirmed after the fetch,
    // where only a definite absence is terminal.
    if !has_commit(&target, sha).unwrap_or(false) {
        // A bound handle's merges land on its own source.
        let upstream = match upstream {
            Some(upstream) => upstream.to_owned(),
            None => template_origin_url(repo_dir)?,
        };
        // Two failure modes, classified differently so a transient blip
        // never permanently loses a ledger entry:
        //   * fetch *errors* (transport, auth, disk-full, offline). A
        //     just-merged sha was pushed to this same origin, so it is
        //     reachable there by construction — a fetch failure is thus
        //     almost always operational, not proof the sha is gone. Return
        //     a *retryable* `Other` so the write-through ledger entry can be
        //     retried/reconciled instead of being permanently dropped. (For
        //     a sha-direct fetch a genuinely-absent object also surfaces as
        //     a fetch error rather than a success-with-absence, so this arm
        //     deliberately errs toward retryable.)
        //   * fetch *succeeds* yet the sha is still absent (below): origin
        //     really does not have it — terminal (`UnresolvableRef`);
        //     retrying cannot conjure it.
        if let Err(e) = fetch_sha_into(&target, &upstream, sha) {
            return Err(CloneError::Other(io::Error::other(format!(
                "record_merged: sha-direct fetch of merged sha {sha} from \
                 origin failed (retryable): {e}"
            ))));
        }
        // After the fetch, only a definite "absent" is terminal: a probe
        // that fails establishes nothing, so it surfaces as retryable.
        let landed = has_commit(&target, sha).map_err(|e| {
            CloneError::Other(io::Error::new(
                e.kind(),
                format!(
                    "record_merged: could not confirm merged sha {sha} after fetching it \
                     from origin (retryable): {e}"
                ),
            ))
        })?;
        if !landed {
            return Err(CloneError::UnresolvableRef {
                refspec: sha.to_string(),
                details: format!(
                    "record_merged: merged sha {sha} not present after \
                     sha-direct fetch from origin (not reachable upstream)"
                ),
            });
        }
    }

    // Write the durable ledger ref. It is named by `sha` itself and only
    // ever set to `sha`, so a concurrent writer can only write the same
    // value, `update-ref` to that value is a no-op under replay, and no
    // namespace operation can reach it — it needs no lock.
    reftxn::set_ref(&target, &refname::merged_ref(sha), sha).map_err(CloneError::from)
}

/// Anchor an **already-present** `sha` under `namespace` by creating a ref
/// under the encoded `namespace` (see [`refname::wip_ref`]) in the retain
/// target — even when the object is already retained under a *different*
/// namespace.
///
/// A dependent/stacked job building on a base a
/// sibling produced must hold its **own** job-scoped retain ref on that
/// base, so the producer's teardown (`drop_retained` of the producer's
/// namespace) can't reclaim the borrowed base out from under it.
///
/// Distinct from [`retain_commits`], which imports each sha by fetching it
/// from a working clone (skipping only the transfer when the mirror already
/// holds the object, and anchoring the caller's namespace either way). This
/// needs no clone: it is a pure `update-ref` against the retain target for
/// a sha that must already be present:
/// - `Ok(true)` — the ref was created (object present).
/// - `Ok(false)` — the object isn't in the retain target; can't anchor a
///   phantom. The caller borrowed a base that was never retained — treat
///   as a precondition violation, not a transient error.
pub(super) fn retain_borrowed(
    repo_dir: &Path,
    namespace: &str,
    sha: &str,
) -> Result<bool, CloneError> {
    let refname = refname::wip_ref(namespace, sha)?;
    let target = source_repo(repo_dir);
    if !target.exists() || !has_commit(&target, sha)? {
        return Ok(false);
    }
    // Present means complete: every object in the mirror arrived with its
    // whole history (see `import_sha`'s quarantine).
    let _lock = PoolLock::acquire_retain(repo_dir)?;
    reftxn::set_ref(&target, &refname, sha)?;
    Ok(true)
}
