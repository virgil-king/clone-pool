//! Claim a destination under the pool lock, then resolve and materialize
//! outside it. Recheck the token before completion or failure cleanup.

use std::io;
use std::path::{Path, PathBuf};

use tracing::{debug, info, warn};

use crate::{
    allocation_token, bind_directory, canonicalize_commit, clones_dir, destination,
    finish_allocation_record, git_command, has_commit, next_slot_index, owns_allocation_record,
    read_pool_anchor, refuse_pushes, remove_allocation_record, remove_failed_allocation,
    reserve_destination, reset_to, resolve_for_allocation, run_git, run_git_logged, source_repo,
    take_free_slot, validate_allocation, write_pool_anchor, CloneError, DirectoryId, PoolLock,
    Session,
};

/// Local clone from `source` to `dest`.
#[tracing::instrument(
    target = "clone_pool",
    level = "info",
    name = "clone_local",
    skip(source, dest),
    fields(source = %source.display(), dest = %dest.display())
)]
pub(super) fn clone_local(source: &Path, dest: &Path) -> io::Result<()> {
    info!(
        target: "clone_pool::clone_local",
        source = %source.display(),
        dest = %dest.display(),
        "clone_local: entry"
    );
    // The single `clone_pool::git` warn/debug breadcrumb (exit code,
    // elapsed_ms, stderr excerpt) is emitted by `run_git_logged`; the
    // surrounding `clone_local` span already carries `source`/`dest`, so a
    // failed clone produces exactly one warn at the git layer.
    let output = run_git_logged(
        git_command().args(["clone"]).arg(source).arg(dest),
        "clone",
        None,
    )?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!("git clone failed: {}", stderr)));
    }
    info!(target: "clone_pool::clone_local", "clone_local: completed");
    Ok(())
}

/// Outcome of the lock-protected claim phase of [`allocate_from`]. Tells the
/// (lock-free) finishing phase which slow path it owes.
pub(super) enum AllocationClaim {
    /// A recycled slot was found, renamed into `dest`, and is ready for
    /// staging ([`prepare_clone`]) and checkout.
    RecycledSlot,
    /// No recycled slot was available; the allocation record reserves
    /// `dest` and the finishing phase must produce a clone there from
    /// scratch (a clone of the mirror).
    FreshClone,
}

/// Allocate a clone that contains `base_commit`, checked out to that commit.
///
/// Tries recycled clones first. If a recycled clone doesn't have the commit,
/// fetches it from the mirror (local, fast). Falls back to a fresh clone of
/// the mirror if no recycled slots exist.
///
/// # Lock scope
///
/// The per-repo exclusive `flock` guards the claim phase.
///
/// 1. Anchor read; on first allocate ever, anchor write.
/// 2. Allocation-record write (reserves `dest` against crash-recovery
///    and the parallel [`crate::reclaim_in`] walker).
/// 3. Slot scan + rename, *or* the decision that no slot exists.
///
/// Resolution, any fresh clone, staging and checkout run without the
/// lock. Finishing the record or recovering a failed claim retakes it.
///
/// This is safe because:
///
/// - Once a slot is renamed into `dest`, the slot path is no longer
///   visible to any other allocator's [`take_free_slot`] scan, so the
///   finishing pass on `dest` cannot race a concurrent claim.
/// - For the fresh-clone fallback, `dest` is a caller-supplied path
///   outside the pool's slot namespace, which [`reserve_destination`]
///   created empty under the lock and the allocation record reserves; no
///   other allocator touches it.
/// - Git publishes objects atomically. A concurrent retain can add
///   objects while the resolver reads the mirror.
/// - `reclaim_in` (which holds the same lock) walks records atomically
///   with respect to the claim phase and sees a self-consistent record
///   set. Its caller asserts that nothing in its scope is in use; if an
///   allocation is still finishing there regardless, its final mark,
///   which retakes the lock, finds the record gone and fails.
///
/// # Crash safety
///
/// The allocation record is written *before* materialization, naming
/// `dest` as the destination this process owns and marked unfinished; it
/// is marked finished only after materialization succeeds. If the process
/// dies anywhere in between, [`crate::RepoPool::adopt`] refuses `dest`, and a
/// later [`crate::RepoPool::discard`], or a [`crate::reclaim_in`] pass over it,
/// force-removes `dest` if it exists and drops the record.
///
/// On a fatal materialization error returned from this call, the partial
/// `dest` is cleaned up and the record is removed before returning (or a
/// recycled slot put back into `clones/`). That cleanup retakes the pool
/// lock and acts only while the record still carries this allocation's
/// token: `dest` is this call's own from [`reserve_destination`] on, unless
/// someone gave the path up with [`crate::RepoPool::discard`] meanwhile and another
/// allocation took it, in which case both are left to that allocation.
///
/// `upstream` is the handle's binding ([`crate::RepoPool::with_upstream`]): a bound
/// allocation resolves `base_commit` against that source; `None` resolves
/// against the mirror's `origin`.
#[tracing::instrument(
    target = "clone_pool",
    level = "info",
    name = "allocate",
    skip(repo_dir, dest, base_commit, upstream, session),
    fields(
        repo_dir = %repo_dir.display(),
        dest = %dest.display(),
        base_commit = %base_commit,
        bound = upstream.is_some(),
    )
)]
pub(super) fn allocate_from(
    repo_dir: &Path,
    dest: &Path,
    base_commit: &str,
    upstream: Option<&str>,
    session: Option<Session<'_>>,
) -> Result<(PathBuf, String), CloneError> {
    let physical = destination(dest)?;
    let dest = physical.as_path();
    // Slots clone/fetch/resolve from the pool source repo (the mirror).
    // The local variable keeps the name `template` since it threads
    // through the materialize helpers' `template` parameter unchanged.
    let template = source_repo(repo_dir);
    info!(
        target: "clone_pool::allocate",
        repo_dir = %repo_dir.display(),
        dest = %dest.display(),
        base_commit = %base_commit,
        "allocate: entry"
    );

    // ----------------------------------------------------------------
    // Phase 1: lock-protected claim.
    //
    // Makes sure the mirror refuses pushes, establishes the anchor on
    // first use, reserves `dest` via an allocation record so a crash
    // mid-materialize is recoverable, and either claims a recycled slot
    // (renaming it to `dest`) or decides we'll fresh-clone. The lock is dropped when this block returns —
    // before any slow git work runs.
    // ----------------------------------------------------------------
    debug!(target: "clone_pool::allocate", "allocate: acquiring pool lock");
    let token = allocation_token();
    let claim_result: Result<AllocationClaim, CloneError> = (|| {
        let _lock = PoolLock::acquire(repo_dir)?;
        debug!(
            target: "clone_pool::allocate",
            "allocate: pool lock held; entering claim phase"
        );
        // Whether this call created `dest`; until it has, a failure must
        // leave `dest` and any record for it alone, as they belong to
        // someone else.
        let mut reserved = false;
        let claimed = claim_destination(
            &template,
            repo_dir,
            dest,
            base_commit,
            &token,
            &mut reserved,
            session,
        );
        if let Err(e) = &claimed {
            // Failure during the claim phase (anchor / reservation /
            // record / rename). Once `dest` was reserved, it and its
            // record are this call's own: drop the record best-effort and
            // remove `dest`, which is still the empty directory the
            // reservation made unless the rename landed. Before that,
            // touch nothing: a refused `dest`, or its record, belongs to
            // someone else. Still under the lock, so no other allocator
            // can have reserved `dest` in between.
            warn!(
                target: "clone_pool::allocate",
                error = ?e,
                reserved,
                "allocate: failed in claim phase"
            );
            if reserved && owns_allocation_record(repo_dir, dest, &token).unwrap_or(false) {
                let _ = std::fs::remove_dir_all(dest);
                remove_allocation_record(repo_dir, dest);
            }
        }
        claimed
    })();
    let claim = claim_result?;
    finish_allocate(
        &template,
        repo_dir,
        dest,
        base_commit,
        &token,
        &claim,
        upstream,
    )?;
    Ok((physical, token))
}

/// The claim phase of [`allocate_from`], run under the pool lock: set up the
/// mirror and anchor, reserve `dest` (setting `reserved` once it has), write
/// its record, and claim a recycled slot or settle on a fresh clone.
fn claim_destination(
    template: &Path,
    repo_dir: &Path,
    dest: &Path,
    base_commit: &str,
    token: &str,
    reserved: &mut bool,
    session: Option<Session<'_>>,
) -> Result<AllocationClaim, CloneError> {
    // A mirror built without the push refusal gets it before the clone
    // this call hands out can push.
    refuse_pushes(template)?;
    if read_pool_anchor(repo_dir)?.is_none() {
        // Local-only: the mirror's own HEAD, read under the pool lock,
        // which must never wait on origin.
        let head = canonicalize_commit(template, "HEAD")?;
        write_pool_anchor(repo_dir, &head)?;
    }
    // Reserve the destination first so a crash during materialization
    // leaves a record that `discard` or `reclaim_in` can resolve. The record
    // uses the physical parent and leaf as its key. Reserving refuses a
    // path that a record holds or where anything exists, and
    // creates `dest` empty: from here on, `dest` and its record are this
    // call's own, and the claim-failure cleanup in `allocate_from` removes
    // only those.
    reserve_destination(repo_dir, dest, base_commit, token, session)?;
    *reserved = true;

    let cd = clones_dir(repo_dir);
    match take_free_slot(&cd, base_commit)? {
        Some(slot_path) => {
            // Atomic claim: after rename, the slot is no longer
            // visible to a concurrent `take_free_slot` scan. We can
            // safely drop the lock and finish prepping `dest`
            // out-of-band.
            debug!(
                target: "clone_pool::allocate",
                slot_path = %slot_path.display(),
                recycled = true,
                "allocate: claim resolved (recycled slot)"
            );
            // Replaces the empty directory `reserve_destination` made.
            let id = DirectoryId::read(&slot_path)?;
            std::fs::rename(&slot_path, dest)?;
            bind_directory(repo_dir, dest, id)?;
            Ok(AllocationClaim::RecycledSlot)
        }
        None => {
            debug!(
                target: "clone_pool::allocate",
                recycled = false,
                "allocate: claim resolved (fresh clone)"
            );
            Ok(AllocationClaim::FreshClone)
        }
    }
}

/// The materialize phase of [`allocate_from`], run with no lock held, and
/// the final mark that the allocation finished.
fn finish_allocate(
    template: &Path,
    repo_dir: &Path,
    dest: &Path,
    base_commit: &str,
    token: &str,
    claim: &AllocationClaim,
    upstream: Option<&str>,
) -> Result<(), CloneError> {
    // ----------------------------------------------------------------
    // Phase 2: lock-free finishing.
    //
    // Slow git work (fetch / clone / reset / clean) on a path the
    // claim phase has already isolated from concurrent allocators.
    // Concurrent allocators with overlapping lifetimes can run their
    // own Phase 2 work in parallel with ours.
    // ----------------------------------------------------------------
    debug!(
        target: "clone_pool::allocate",
        "allocate: entering lock-free finishing phase"
    );
    let materialize_result = materialize_allocation(
        template,
        repo_dir,
        dest,
        base_commit,
        token,
        claim,
        upstream,
    );
    if let Err(e) = materialize_result {
        warn!(
            target: "clone_pool::allocate",
            error = ?e,
            "allocate: failed in materialization phase"
        );
        remove_failed_allocation(repo_dir, dest, token);
        return Err(e);
    }
    // The record is marked finished last, so a process killed at any
    // earlier point leaves a clone that `adopt` refuses. A failure here
    // cleans nothing up: the record may be gone because a release or
    // reclaim took `dest`, which may by now hold another allocation, and
    // a clone left with its record unfinished is never adopted anyway.
    finish_allocation_record(repo_dir, dest, Some(token))?;
    info!(
        target: "clone_pool::allocate",
        "allocate: materialization complete"
    );
    Ok(())
}

/// [`allocate_from`] for an unbound handle. Test shorthand.
#[cfg(test)]
pub(super) fn allocate(
    repo_dir: &Path,
    dest: &Path,
    base_commit: impl AsRef<str>,
) -> Result<(), CloneError> {
    allocate_from(repo_dir, dest, base_commit.as_ref(), None, None).map(drop)
}

/// Resolve once, clone if necessary, and check out the pinned id without
/// holding the pool lock. On failure, restore a recycled slot under the
/// lock. The caller cleans up any remaining partial destination.
#[tracing::instrument(
    target = "clone_pool",
    level = "info",
    name = "materialize_allocation",
    // `upstream` stays out of the span: a source URL may carry credentials.
    skip(template, repo_dir, dest, base_commit, claim, upstream),
    fields(dest = %dest.display(), bound = upstream.is_some())
)]
pub(super) fn materialize_allocation(
    template: &Path,
    repo_dir: &Path,
    dest: &Path,
    base_commit: &str,
    token: &str,
    claim: &AllocationClaim,
    upstream: Option<&str>,
) -> Result<(), CloneError> {
    // Resolution may contact a remote. Check again before writing to the
    // destination, even when the claim was valid before resolution.
    let validate = || validate_allocation(repo_dir, dest, token);
    let claim_kind: &str = match claim {
        AllocationClaim::RecycledSlot => "RecycledSlot",
        AllocationClaim::FreshClone => "FreshClone",
    };
    info!(
        target: "clone_pool::materialize",
        claim = %claim_kind,
        base_commit = %base_commit,
        dest = %dest.display(),
        "materialize_allocation: entry"
    );
    let finish = (|| -> Result<(), CloneError> {
        let sha = resolve_for_allocation(template, base_commit, upstream)?;
        debug!(target: "clone_pool::materialize", %sha, "materialize: pinned commit");
        validate()?;
        if matches!(claim, AllocationClaim::FreshClone) {
            clone_local(template, dest)?;
            validate()?;
        }
        prepare_clone(dest, template, &sha)?;
        validate()?;
        reset_to(dest, &sha)?;
        Ok(())
    })();
    let e = match (claim, finish) {
        (AllocationClaim::RecycledSlot, Err(e)) => e,
        (_, result) => return result,
    };
    warn!(
        target: "clone_pool::materialize",
        error = ?e,
        "materialize: RecycledSlot finishing failed; restoring slot"
    );
    // A second failure during recovery must preserve the resolution
    // verdict. Hold the lock only while choosing and restoring a slot.
    let restore = (|| -> Result<(), String> {
        let _lock = PoolLock::acquire(repo_dir).map_err(|lock_err| {
            format!("; additionally failed to re-acquire the pool lock: {lock_err}")
        })?;
        // A path discarded and allocated again meanwhile holds
        // another allocation's clone, which stays where it is.
        match owns_allocation_record(repo_dir, dest, token) {
            Ok(true) => {}
            Ok(false) => {
                return Err(format!(
                    "; the slot was not restored: {} was discarded \
                     meanwhile, and may hold another allocation",
                    dest.display()
                ));
            }
            Err(read_err) => {
                return Err(format!(
                    "; additionally failed to read the allocation record: {read_err}"
                ));
            }
        }
        let cd = clones_dir(repo_dir);
        std::fs::create_dir_all(&cd).map_err(|mkdir_err| {
            format!(
                "; additionally failed to create {}: {mkdir_err}",
                cd.display()
            )
        })?;
        let slot = next_slot_index(&cd).map_err(|slot_err| {
            format!(
                "; additionally failed to pick a free slot in {}: {slot_err}",
                cd.display()
            )
        })?;
        let restored = cd.join(slot.to_string());
        std::fs::rename(dest, &restored).map_err(|rename_err| {
            format!(
                "; additionally failed to restore slot to {}: {rename_err}",
                restored.display()
            )
        })
    })();
    if let Err(annotation) = restore {
        // Restoration failed — fall through to the
        // wrapper's `remove_dir_all` to avoid leaking a
        // half-prepared dest. Annotate the original error
        // so the operator sees both causes, *keeping its
        // variant*.
        warn!(
            target: "clone_pool::materialize",
            restore_error = %annotation,
            "materialize: slot restoration also failed"
        );
        return Err(match e {
            CloneError::UnresolvableRef { refspec, details } => CloneError::UnresolvableRef {
                refspec,
                details: format!("{details}{annotation}"),
            },
            other => CloneError::Other(io::Error::other(format!("{other}{annotation}"))),
        });
    }
    Err(e)
}

/// Stage a resolved commit without moving HEAD. The caller can still
/// validate ownership or mark a live record unfinished before checkout.
pub(super) fn prepare_clone(dest: &Path, template: &Path, base_commit: &str) -> io::Result<()> {
    debug!(
        target: "clone_pool::prepare_clone",
        dest = %dest.display(),
        template = %template.display(),
        base_commit = %base_commit,
        "prepare_clone: entry"
    );
    let has = has_commit(dest, base_commit)?;
    debug!(
        target: "clone_pool::prepare_clone",
        has = has,
        "prepare_clone: probe complete"
    );
    if !has {
        let template_str = template
            .to_str()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 template path"))?;
        debug!(
            target: "clone_pool::prepare_clone",
            sha = %base_commit,
            "prepare_clone: sha-direct fetching from template"
        );
        // The mirror's labels can lag upstream and retained work may
        // have no branch at all. Fetch the exact object by id.
        if let Err(e) = run_git(
            dest,
            &[
                "fetch",
                "--no-tags",
                "--no-write-fetch-head",
                template_str,
                base_commit,
            ],
        ) {
            warn!(
                target: "clone_pool::prepare_clone",
                error = %e,
                "prepare_clone: fetch from template failed"
            );
            return Err(e);
        }
    }
    Ok(())
}
