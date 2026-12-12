//! Recycle slots under the pool lock. Sanitize before publishing a slot.
//! In-place reuse brackets checkout with unfinished and finished record writes.

use std::io;
use std::path::{Path, PathBuf};

use tracing::{debug, warn};

use crate::{
    canonicalize_commit, clones_dir, finish_allocation_record, has_commit, has_uncommitted_changes,
    list_refs, prepare_clone, read_pool_anchor, remove_allocation_record, run_git, source_repo,
    unfinish_allocation_record, PoolLock,
};

/// Reset a clone to a clean state at a specific commit, then remove untracked
/// files — but deliberately **keep gitignored ones** (`git clean -fd`, *not*
/// `-fdx`). The gitignored footprint is the project's build cache (`target/`,
/// `node_modules/`, …); preserving it across recycle is the whole point of a
/// warm clone pool, so a reused slot hands the next allocator an incremental
/// build instead of a cold one. Disk is bounded by slot eviction
/// ([`clean_clones`]), not by wiping the cache on every reset.
pub(super) fn reset_to(dir: &Path, commit: impl AsRef<str>) -> io::Result<()> {
    let commit = commit.as_ref();
    debug!(
        target: "clone_pool::reset_to",
        dir = %dir.display(),
        commit = %commit,
        "reset_to: entry"
    );
    if let Err(e) = run_git(dir, &["checkout", "--detach", commit]) {
        warn!(
            target: "clone_pool::reset_to",
            dir = %dir.display(),
            commit = %commit,
            error = %e,
            "reset_to: checkout failed"
        );
        return Err(e);
    }
    if let Err(e) = run_git(dir, &["reset", "--hard", commit]) {
        warn!(
            target: "clone_pool::reset_to",
            dir = %dir.display(),
            commit = %commit,
            error = %e,
            "reset_to: reset --hard failed"
        );
        return Err(e);
    }
    if let Err(e) = run_git(dir, &["clean", "-fd"]) {
        warn!(
            target: "clone_pool::reset_to",
            dir = %dir.display(),
            error = %e,
            "reset_to: clean -fd failed"
        );
        return Err(e);
    }
    Ok(())
}

/// Discard all uncommitted changes (tracked + untracked) in place.
/// The clone stays at its current HEAD; only the working-tree deltas are
/// dropped. Useful when abandoning an agent's in-progress work.
pub(super) fn discard_changes(dir: &Path) -> io::Result<()> {
    run_git(dir, &["reset", "--hard", "HEAD"])?;
    run_git(dir, &["clean", "-fd"])?;
    Ok(())
}

/// Delete every `refs/retained/**` ref from a clone's local refs.
///
/// Called before recycling a clone or reusing it in place,
/// so retained refs from one job never leak into the next allocator that
/// claims the slot. The mirror is the authoritative store for retained
/// commits — clones should never carry `refs/retained/**` of their own
/// once they're back in the pool.
///
/// Listing uses `for-each-ref --format=%(refname) refs/retained` and each
/// match is deleted with `update-ref -d`. A clone with no such refs is a
/// no-op (the for-each-ref output is empty). Caller must hold the pool
/// lock. A listing or deletion error stops cleanup.
fn strip_retained_refs(clone_dir: &Path) -> io::Result<()> {
    for refname in list_refs(clone_dir, "%(refname)", "refs/retained")? {
        run_git(clone_dir, &["update-ref", "-d", &refname])?;
    }
    Ok(())
}

#[cfg(test)]
pub(super) fn release(clone_dir: &Path, repo_dir: &Path) -> io::Result<()> {
    release_locked(clone_dir, repo_dir, &PoolLock::acquire(repo_dir)?, false)
}

/// Release a repo clone back to the pool for reuse.
///
/// Unless explicitly discarded, tracked changes block release. Untracked
/// files are cleaned up automatically. On success, resets and moves to a
/// free slot inside `<repo_dir>/clones/`.
///
/// Ordering contract (all under one pool-lock acquisition):
/// 1. anchor check — reject misrouted clones before touching them
/// 2. reject tracked changes unless the caller requested their removal
/// 3. sanitize — reset, clean and strip clone-local retained refs
/// 4. rename into the next free slot
/// 5. drop the allocation record
///
/// The anchor check must be under the lock to close a TOCTOU against a
/// concurrent [`crate::allocate_from`] that may be writing the anchor for a brand-new
/// pool. Lock-hold is bounded by the cost of `git clean -fd`, which
/// scales with the *untracked* footprint of the clone (build artifacts,
/// generated files) — not by tracked-file changes. For pools backed by
/// repos with large build trees this can be seconds, not milliseconds.
pub(super) fn release_locked(
    clone_dir: &Path,
    repo_dir: &Path,
    _lock: &PoolLock,
    discard_edits: bool,
) -> io::Result<()> {
    if let Some(anchor) = read_pool_anchor(repo_dir)? {
        if !has_commit(clone_dir, &anchor)? {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "clone at {} does not contain pool anchor commit {} \
                     (likely released to the wrong pool — anchor commit \
                     absent from clone's object database)",
                    clone_dir.display(),
                    anchor
                ),
            ));
        }
    }
    if !discard_edits && has_uncommitted_changes(clone_dir)? {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "clone at {} has uncommitted changes, cannot release",
                clone_dir.display()
            ),
        ));
    }
    sanitize_clone(clone_dir)?;
    move_to_slot(clone_dir, repo_dir)?;
    // Best-effort: drop the allocation record now that the clone is
    // back in the recycled pool. We do this while still holding the
    // lock so `reclaim_in` never sees a phantom entry.
    remove_allocation_record(repo_dir, clone_dir);
    Ok(())
}

/// Under the pool lock, remove job state while keeping ignored build caches.
/// Only a fully sanitized clone may be moved into a recycled slot.
pub(super) fn sanitize_clone(clone_dir: &Path) -> io::Result<()> {
    run_git(clone_dir, &["reset", "--hard", "HEAD"])?;
    run_git(clone_dir, &["clean", "-fd"])?;
    strip_retained_refs(clone_dir)
}

/// Move a sanitized clone under the pool lock. A move failure leaves the
/// allocation in place for retry, even during reclaim.
pub(super) fn move_to_slot(clone_dir: &Path, repo_dir: &Path) -> io::Result<()> {
    let cd = clones_dir(repo_dir);
    std::fs::create_dir_all(&cd)?;
    let slot = next_slot_index(&cd)?;
    std::fs::rename(clone_dir, cd.join(slot.to_string()))
}

/// Re-base a live clone onto `new_commit` in place, without releasing
/// it back to the pool and re-allocating.
///
/// The public method resolves bound requests before entering here.
/// Unbound requests give the live clone precedence. Stage the target
/// before marking the record unfinished so a failed fetch leaves the
/// clone adoptable. Only the anchor and record checks take the pool lock.
pub(super) fn reuse_at(clone_dir: &Path, repo_dir: &Path, new_commit: &str) -> io::Result<()> {
    // ----------------------------------------------------------------
    // Phase 1: lock-protected anchor check.
    //
    // The anchor is shared pool state. Reading it under the lock closes
    // a TOCTOU against a concurrent `allocate` writing the anchor for a
    // brand-new pool. The lock is dropped when this block returns —
    // before any slow git work runs.
    // ----------------------------------------------------------------
    {
        let _lock = PoolLock::acquire(repo_dir)?;
        if let Some(anchor) = read_pool_anchor(repo_dir)? {
            if !has_commit(clone_dir, &anchor)? {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "clone at {} does not contain pool anchor commit {} \
                         (likely a clone from the wrong pool — anchor commit \
                         absent from clone's object database)",
                        clone_dir.display(),
                        anchor
                    ),
                ));
            }
        }
    }
    let template = source_repo(repo_dir);
    let sha = if has_commit(clone_dir, new_commit)? {
        canonicalize_commit(clone_dir, new_commit)?
    } else {
        if !has_commit(&template, new_commit)? {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "reuse_at: {new_commit} is in neither the clone at {} nor the pool's mirror",
                    clone_dir.display()
                ),
            ));
        }
        let sha = canonicalize_commit(&template, new_commit)?;
        prepare_clone(clone_dir, &template, &sha)?;
        sha
    };
    let recorded = unfinish_allocation_record(repo_dir, clone_dir, new_commit)?;
    reset_to(clone_dir, &sha)?;
    strip_retained_refs(clone_dir)?;
    if let Some(token) = recorded {
        finish_allocation_record(repo_dir, clone_dir, token.as_deref())?;
    }
    Ok(())
}

/// Remove all recycled slots for a named repo in the pool.
///
/// Takes the pool lock for the repo, then removes the entire
/// `<repo_dir>/clones/` subdirectory. The repo's other state
/// (mirror, anchor, lock, allocated) is untouched — only the recycled
/// slots are wiped.
pub(super) fn clean_clones(repo_dir: &Path) -> io::Result<()> {
    let cd = clones_dir(repo_dir);
    if !cd.exists() {
        return Ok(());
    }
    let _lock = PoolLock::acquire(repo_dir)?;
    match std::fs::remove_dir_all(&cd) {
        Ok(()) => Ok(()),
        // Idempotent under concurrency: the `exists` check above is a
        // TOCTOU against a racing `clean`/`clean_all` on the same repo —
        // both can observe the directory present, then serialize on the
        // lock, and the loser would otherwise fail on an already-removed
        // directory. A missing clones dir means the eviction is already
        // done, which is exactly what this call wanted.
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

pub(super) fn next_slot_index(clones_dir: &Path) -> io::Result<u32> {
    if !clones_dir.exists() {
        return Ok(0);
    }
    let mut max = 0u32;
    for entry in std::fs::read_dir(clones_dir)? {
        let entry = entry?;
        if let Some(name) = entry.file_name().to_str() {
            if let Ok(n) = name.parse::<u32>() {
                max = max.max(n + 1);
            }
        }
    }
    Ok(max)
}

/// Find a free slot that contains the target commit. Falls back to any
/// free slot if none have it.
pub(super) fn take_free_slot(
    clones_dir: &Path,
    preferred_commit: &str,
) -> io::Result<Option<PathBuf>> {
    if !clones_dir.exists() {
        return Ok(None);
    }
    let mut fallback: Option<PathBuf> = None;
    for entry in std::fs::read_dir(clones_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let path = entry.path();
        if has_commit(&path, preferred_commit).unwrap_or(false) {
            return Ok(Some(path));
        }
        if fallback.is_none() {
            fallback = Some(path);
        }
    }
    Ok(fallback)
}
