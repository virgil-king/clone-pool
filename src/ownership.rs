//! Verify destination identity, owner and token against allocation records.
//! Only a finished record can be adopted. Recovery checks identity before cleanup.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::{
    allocated_dir, git_command, move_to_slot, run_git_logged, sanitize_clone, CloneError, PoolLock,
    Session,
};

/// On-disk allocation record. One JSON file per live clone sits
/// under `<repo_dir>/allocated/`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct AllocationRecord {
    /// The process that allocated the clone, for diagnostics only. Nothing
    /// asks whether it is alive: a clone outlives the process that
    /// allocated it whenever another adopts it, so that process's liveness
    /// says nothing about whether the clone is in use.
    pub(super) pid: u32,
    #[serde(default)]
    pub(super) owner: Owner,
    pub(super) dest_path: PathBuf,
    #[serde(default)]
    pub(super) directory: Option<DirectoryId>,
    pub(super) allocated_at: u64,
    /// The commit-ish the clone was last asked for: by the allocation, or
    /// by the latest [`crate::reuse_at`].
    pub(super) base_commit: String,
    /// Whether the allocation, or the latest [`crate::reuse_at`], finished
    /// putting the clone at `base_commit` (the clone's user may have moved
    /// it since). The record is written with `false` before an allocation
    /// or [`crate::reuse_at`] touches the clone, and set to `true` only once it
    /// has finished, so a process killed in between leaves a record that
    /// says so. [`crate::RepoPool::adopt`] refuses
    /// an unfinished clone, and [`crate::RepoPool::discard`] and [`reclaim_in`]
    /// remove one.
    ///
    /// A missing flag defaults to finished. Identity is checked separately.
    #[serde(default = "record_without_finished_flag")]
    pub(super) finished: bool,
    /// Names the allocation that wrote the record ([`allocation_token`]),
    /// so that its failure cleanup, slot restore and final mark act only
    /// while the record, and so `dest`, are still its own: a path given up
    /// with [`crate::RepoPool::discard`] and allocated again meanwhile carries
    /// another token. A record without one was written by an older binary.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) token: Option<String>,
}

fn record_without_finished_flag() -> bool {
    true
}

/// An absent owner field cannot prove that a clone was acquired anonymously.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Owner {
    #[default]
    Unknown,
    Anonymous,
    Session(String),
}

/// Version 3 distinguishes anonymous and session acquisitions.
pub(super) const ALLOCATION_RECORD_SCHEMA_VERSION: u32 = 3;

#[derive(Debug, Serialize, Deserialize)]
pub(super) struct AllocationEnvelope {
    pub(super) schema_version: u32,
    #[serde(flatten)]
    pub(super) record: AllocationRecord,
}

/// Hash only resolved destinations. A key locates a record, never authorizes it.
pub(super) fn slot_id_for(dest: &Path) -> String {
    let mut hasher = DefaultHasher::new();
    dest.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// Resolve existing components in filesystem order. A missing suffix is
/// safe to append only if it contains ordinary names (no dangling link or
/// unresolved parent traversal).
fn physical_path(path: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let mut prefix = absolute.as_path();
    loop {
        match prefix.canonicalize() {
            Ok(real) if prefix == absolute => return Ok(real),
            Ok(real) => return Ok(real.join(absolute.strip_prefix(prefix).unwrap())),
            Err(e)
                if e.kind() == io::ErrorKind::NotFound
                    && !dest_exists(prefix)?
                    && prefix.file_name().is_some() =>
            {
                prefix = prefix.parent().unwrap();
            }
            Err(e) => return Err(e),
        }
    }
}

/// Keep the leaf opaque so even a dangling symlink occupies the destination.
pub(super) fn destination(path: &Path) -> io::Result<PathBuf> {
    let absolute = std::path::absolute(path)?;
    let name = absolute.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "allocation requires a directory name",
        )
    })?;
    Ok(physical_path(absolute.parent().unwrap())?.join(name))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct DirectoryId {
    device: u64,
    inode: u64,
    created: SystemTime,
}

impl DirectoryId {
    pub(super) fn read(path: &Path) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = path.symlink_metadata()?;
        if !meta.is_dir() {
            return Err(io::Error::other(format!(
                "expected a directory at {}",
                path.display()
            )));
        }
        // Inodes can be reused immediately after deletion.
        Ok(Self {
            device: meta.dev(),
            inode: meta.ino(),
            created: meta.created()?,
        })
    }
}

impl AllocationRecord {
    /// A missing destination permits record cleanup only. Never infer
    /// ownership of a present directory from its name or Git history.
    pub(super) fn validate(&self, dest: &Path) -> io::Result<bool> {
        if !self.dest_path.is_absolute()
            || self.dest_path.as_os_str() != dest.as_os_str()
            || destination(dest)?.as_os_str() != dest.as_os_str()
        {
            return Err(io::Error::other(format!(
                "allocation path mismatch at {}",
                dest.display()
            )));
        }
        if !dest_exists(dest)? {
            return Ok(false);
        }
        if self.token.is_none() || self.directory.as_ref() != Some(&DirectoryId::read(dest)?) {
            return Err(io::Error::other(format!(
                "missing or mismatched allocation identity at {}",
                dest.display()
            )));
        }
        Ok(true)
    }
}

pub(super) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Path of the allocation record for a clone at `dest`.
pub(super) fn allocation_record_path(repo_dir: &Path, dest: &Path) -> PathBuf {
    allocated_dir(repo_dir).join(format!("{}.json", slot_id_for(dest)))
}

pub(super) enum DiscardGuard<'a> {
    Any,
    Anonymous,
    Allocation(&'a str),
    Missing,
}

/// [`crate::RepoPool::discard`]: under the pool lock, remove the verified clone at
/// `clone_dir`, then its allocation record. The record goes last, so a
/// process killed part way leaves at worst a record whose clone is gone,
/// which a second `discard` removes.
pub(super) fn discard(
    repo_dir: &Path,
    clone_dir: &Path,
    guard: DiscardGuard<'_>,
) -> io::Result<()> {
    let _lock = PoolLock::acquire(repo_dir)?;
    let record_path = allocation_record_path(repo_dir, clone_dir);
    let record = match read_allocation_record(&record_path) {
        Ok(record) => record,
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if !matches!(guard, DiscardGuard::Any) && !dest_exists(clone_dir)? {
                return Ok(());
            }
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "discard: no allocation record for {} in pool {}; it is not a \
                     clone of this pool, so it is left alone",
                    clone_dir.display(),
                    repo_dir.display()
                ),
            ));
        }
        Err(e) => return Err(e),
    };
    match guard {
        DiscardGuard::Any => (),
        DiscardGuard::Allocation(token) if record.token.as_deref() != Some(token) => {
            return Err(io::Error::other("stale allocation"))
        }
        _ if record.owner != Owner::Anonymous => {
            return Err(io::Error::other("expected an anonymous allocation"))
        }
        _ => (),
    }
    if record.validate(clone_dir)? {
        if matches!(guard, DiscardGuard::Missing) {
            return Err(io::Error::other("allocation directory is present"));
        }
        std::fs::remove_dir_all(clone_dir)?;
    }
    std::fs::remove_file(&record_path)
}

/// Claim `dest` for the allocation `token` names, under the pool lock:
/// refuse it if an allocation record reserves it
/// ([`CloneError::DestinationAllocated`]) or if anything exists there
/// ([`CloneError::DestinationExists`]), and otherwise write its unfinished
/// record and create it as an empty directory, making its missing parents
/// first. If identity cannot be persisted, leave the reservation for inspection.
///
/// `create_dir` is the final existence check, so the answer cannot go
/// stale between checking and creating.
///
/// A record reserves the path even when its clone is gone, whoever wrote
/// it: an allocation or [`crate::reuse_at`] may still be running there, or a
/// process that allocated or adopted the clone may still hold a handle
/// whose methods would run git in the new clone — or, while it is still the
/// empty directory made here, in whatever repository encloses it. The pool
/// cannot tell, so the path stays reserved until the caller gives it up
/// with [`crate::RepoPool::discard`] or [`crate::RepoPool::reclaim_in`]. So allocation
/// never replaces a record.
pub(super) fn reserve_destination(
    repo_dir: &Path,
    dest: &Path,
    base_commit: &str,
    token: &str,
    session: Option<Session<'_>>,
) -> Result<(), CloneError> {
    match read_allocation_record(&allocation_record_path(repo_dir, dest)) {
        Ok(record) if !dest_exists(dest)? => {
            return Err(CloneError::DestinationAllocated {
                path: dest.to_path_buf(),
                pid: record.pid,
            });
        }
        // A record whose clone is still there is refused below, as an
        // existing destination.
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        // A record that cannot be read may belong to a live allocation.
        Err(e) => return Err(e.into()),
    }
    let exists = || CloneError::DestinationExists {
        path: dest.to_path_buf(),
    };
    // Checked before the record is written, so a refusal leaves any record
    // there (a live clone's) as it was.
    if dest_exists(dest)? {
        return Err(exists());
    }
    let parent = dest.parent().unwrap();
    std::fs::create_dir_all(parent)?;
    // Fail before claiming anything on filesystems without birth times.
    DirectoryId::read(parent)?;
    if destination(dest)? != dest {
        return Err(io::Error::other("allocation parent changed during reservation").into());
    }
    // Publish the index first. A reader must take this pool lock before
    // deciding that the new token is stale.
    let owner = match session {
        Some(session) => {
            session.publish(repo_dir, dest, base_commit, token)?;
            Owner::Session(session.id.to_owned())
        }
        None => Owner::Anonymous,
    };
    write_allocation_record(repo_dir, dest, base_commit, token, owner)?;
    match std::fs::create_dir(dest) {
        Ok(()) => bind_directory(repo_dir, dest, DirectoryId::read(dest)?).map_err(Into::into),
        Err(e) => {
            // Something outside the pool made `dest` since the check, or
            // it cannot be made: the record just written is the only
            // thing this call made.
            remove_allocation_record(repo_dir, dest);
            if e.kind() == io::ErrorKind::AlreadyExists {
                Err(exists())
            } else {
                Err(e.into())
            }
        }
    }
}

/// Whether anything — a directory, a file, a symlink even if dangling — is
/// at `path`.
fn dest_exists(path: &Path) -> io::Result<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// Write the record that reserves `dest` for the allocation `token` names,
/// marked unfinished; [`finish_allocation_record`] marks it finished.
pub(super) fn write_allocation_record(
    repo_dir: &Path,
    dest: &Path,
    base_commit: &str,
    token: &str,
    owner: Owner,
) -> io::Result<()> {
    write_allocation_record_file(
        repo_dir,
        &AllocationRecord {
            owner,
            pid: std::process::id(),
            dest_path: dest.to_path_buf(),
            directory: None,
            allocated_at: now_unix_secs(),
            base_commit: base_commit.to_string(),
            finished: false,
            token: Some(token.to_string()),
        },
    )
}

/// Persist the identity while the claim lock is held, before Git runs.
pub(super) fn bind_directory(repo_dir: &Path, dest: &Path, id: DirectoryId) -> io::Result<()> {
    if !update_allocation_record(repo_dir, dest, |r| r.directory = Some(id))? {
        return Err(io::Error::other("allocation record vanished during claim"));
    }
    Ok(())
}

/// A token naming one allocation, unique across the processes sharing a
/// pool: the pid, the time and a per-process counter.
pub(super) fn allocation_token() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{}-{nanos}-{n}", std::process::id())
}

pub(super) fn validate_allocation(
    repo_dir: &Path,
    dest: &Path,
    token: &str,
) -> io::Result<AllocationRecord> {
    let record = read_allocation_record(&allocation_record_path(repo_dir, dest))?;
    if record.token.as_deref() != Some(token) || !record.validate(dest)? {
        return Err(io::Error::other("stale allocation"));
    }
    Ok(record)
}

/// Whether the record for `dest` is the one the allocation `token` names
/// wrote. Call with the pool lock held, so the answer stays true while the
/// caller acts on it.
pub(super) fn owns_allocation_record(
    repo_dir: &Path,
    dest: &Path,
    token: &str,
) -> io::Result<bool> {
    match read_allocation_record(&allocation_record_path(repo_dir, dest)) {
        Ok(record) if record.token.as_deref() == Some(token) => {
            record.validate(dest)?;
            Ok(true)
        }
        Ok(_) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

/// After a failed materialization, remove `dest` and its record under the
/// pool lock, if the record is still the one the allocation `token` names
/// wrote. If it is not, the path was discarded and allocated again
/// meanwhile, and both belong to someone else. Best-effort: anything left
/// carries an unfinished record, which `adopt` refuses and reclaim removes.
pub(super) fn remove_failed_allocation(repo_dir: &Path, dest: &Path, token: &str) {
    let Ok(_lock) = PoolLock::acquire(repo_dir) else {
        return;
    };
    if owns_allocation_record(repo_dir, dest, token).unwrap_or(false) {
        let _ = std::fs::remove_dir_all(dest);
        remove_allocation_record(repo_dir, dest);
    }
}

/// Mark the record for `dest` unfinished and naming `base_commit`, before
/// [`crate::reuse_at`] moves the clone. Returns the record's token, for
/// [`finish_allocation_record`] to check that the record is still the same
/// one, or `None` if there was no record: with none, no handle can be
/// adopted for `dest`, so there is nothing to mark. Holds the pool lock, as
/// [`finish_allocation_record`] does.
pub(super) fn unfinish_allocation_record(
    repo_dir: &Path,
    dest: &Path,
    base_commit: &str,
) -> io::Result<Option<Option<String>>> {
    let _lock = PoolLock::acquire(repo_dir)?;
    let mut token = None;
    let found = update_allocation_record(repo_dir, dest, |record| {
        record.finished = false;
        record.base_commit = base_commit.to_string();
        token = record.token.clone();
    })?;
    Ok(found.then_some(token))
}

/// Mark the record for `dest` finished, once an allocation or
/// [`crate::reuse_at`] has left the clone at the commit it records. Holds the pool
/// lock so the write cannot race a release or reclaim removing the record.
///
/// The record must still exist: one that went while the clone was being
/// made was removed by a release or reclaim acting on this clone, and the
/// caller must not report success. The caller passes the record's `token`
/// (an allocation its own, [`crate::reuse_at`] the one it saw when it marked the
/// record unfinished), and the record must still carry it: another means
/// the path was discarded and allocated again meanwhile, and that
/// allocation's record is left alone. `None`, for a record an older binary
/// wrote, checks nothing.
pub(super) fn finish_allocation_record(
    repo_dir: &Path,
    dest: &Path,
    token: Option<&str>,
) -> io::Result<()> {
    let _lock = PoolLock::acquire(repo_dir)?;
    match read_allocation_record(&allocation_record_path(repo_dir, dest)) {
        Ok(mut record) if token.is_none() || record.token.as_deref() == token => {
            if !record.validate(dest)? {
                return Err(io::Error::other("allocation directory vanished"));
            }
            record.finished = true;
            write_allocation_record_file(repo_dir, &record)
        }
        Ok(_) => Err(io::Error::other(format!(
            "the allocation record for {} now belongs to another allocation \
             (discarded and allocated again while the clone was being made?)",
            dest.display()
        ))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "the allocation record for {} was removed while the clone was being \
                 made (released or reclaimed meanwhile?)",
                dest.display()
            ),
        )),
        Err(e) => Err(e),
    }
}

/// Rewrite the record for `dest` through `change`. Returns whether there
/// was one to rewrite.
fn update_allocation_record(
    repo_dir: &Path,
    dest: &Path,
    change: impl FnOnce(&mut AllocationRecord),
) -> io::Result<bool> {
    let mut record = match read_allocation_record(&allocation_record_path(repo_dir, dest)) {
        Ok(record) => record,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(e),
    };
    change(&mut record);
    write_allocation_record_file(repo_dir, &record)?;
    Ok(true)
}

/// Atomically write `record`, keyed by its `dest_path`. Creates the
/// allocated dir on first use. Tempfile + rename keeps the file
/// torn-free for any concurrent reader.
fn write_allocation_record_file(repo_dir: &Path, record: &AllocationRecord) -> io::Result<()> {
    let alloc_dir = allocated_dir(repo_dir);
    std::fs::create_dir_all(&alloc_dir)?;
    let slot = slot_id_for(&record.dest_path);
    let target = alloc_dir.join(format!("{}.json", slot));

    let envelope = AllocationEnvelope {
        schema_version: ALLOCATION_RECORD_SCHEMA_VERSION,
        record: record.clone(),
    };
    let bytes = serde_json::to_vec_pretty(&envelope)
        .map_err(|e| io::Error::other(format!("serializing allocation record: {e}")))?;

    let tmp = alloc_dir.join(format!(".{}.json.tmp-{}", slot, std::process::id()));
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp)?;
        f.write_all(&bytes)?;
        f.sync_all()?;
    }
    std::fs::rename(&tmp, &target)?;
    Ok(())
}

/// Remove the record for a clone at `dest`. Best-effort; missing
/// records (eg. from a pool that predates this version) are ignored.
pub(super) fn remove_allocation_record(repo_dir: &Path, dest: &Path) {
    let alloc_dir = allocated_dir(repo_dir);
    let slot = slot_id_for(dest);
    let _ = std::fs::remove_file(alloc_dir.join(format!("{}.json", slot)));
}

/// Read a single allocation record. Returns an error for malformed or
/// schema-mismatched files so the caller can decide whether to skip
/// or surface the failure.
pub(super) fn read_allocation_record(path: &Path) -> io::Result<AllocationRecord> {
    let bytes = std::fs::read(path)?;
    let mut env: AllocationEnvelope = serde_json::from_slice(&bytes).map_err(|e| {
        io::Error::other(format!("parsing allocation record {}: {e}", path.display()))
    })?;
    if env.schema_version == 1 {
        env.record.directory = None;
    } else if env.schema_version == 2 {
        env.record.owner = Owner::Unknown;
    } else if env.schema_version != ALLOCATION_RECORD_SCHEMA_VERSION {
        return Err(io::Error::other(format!(
            "allocation record {} has schema_version {} (expected {})",
            path.display(),
            env.schema_version,
            ALLOCATION_RECORD_SCHEMA_VERSION,
        )));
    }
    Ok(env.record)
}

/// Reclaim every allocation whose `dest_path` lies within `scope`. The
/// caller asserts that nothing there is in use: no process holds a handle
/// to those clones or is allocating or running [`crate::reuse_at`] there. For each
/// record in scope:
///
/// - If the record says the allocation, or a `reuse_at`, did not
///   finish, `dest_path` is force-removed.
/// - Otherwise, if `dest_path` is a valid clone, it is force-cleaned
///   (`git reset --hard HEAD` + `git clean -fd`) and renamed into a
///   fresh recycled slot under `<repo_dir>/clones/`. A missing `.git`
///   permits removal, a redirected or unverifiable worktree stops the pass.
/// - If `dest_path` is gone (record outlived its clone), nothing on
///   disk changes.
///
/// Successfully processed records are removed. Records whose
/// `dest_path` is outside `scope` are left untouched.
///
/// Scope and destinations use physical paths. An unverifiable directory
/// stops the pass with its record intact.
///
/// Returns the number of in-scope records *processed*, regardless of
/// whether they corresponded to a reclaimable slot, a half-formed
/// directory, or a phantom. Errors are propagated — a partial pass is
/// possible (earlier records processed before a later failure).
///
/// Safe to call multiple times; holds the same exclusive `flock` as
/// [`crate::allocate_from`] and [`crate::release_locked`] so it never races their claims. What
/// happens to an allocation or [`crate::reuse_at`] still running in scope,
/// contrary to the caller's assertion, is described at
/// [`crate::RepoPool::reclaim_in`].
///
/// Returns `CloneError`, not `io::Error`, because it propagates
/// [`reclaim_one`]'s errors verbatim. An `io::Result` here would
/// funnel those through `impl From<CloneError> for io::Error`, which
/// flattens every non-`Other` variant to its message text — silently
/// converting a terminal classification into a retryable one for the
/// public wrapper that re-wraps the result.
#[tracing::instrument(
    target = "clone_pool",
    level = "info",
    name = "reclaim",
    skip(repo_dir, scope),
    fields(repo_dir = %repo_dir.display(), scope = %scope.display())
)]
pub(super) fn reclaim_in(repo_dir: &Path, scope: &Path) -> Result<usize, CloneError> {
    let scope = physical_path(scope)?;
    info!(
        target: "clone_pool::reclaim",
        scope = %scope.display(),
        "reclaim_in: entry"
    );
    // Serialize with concurrent allocate/release on the same pool.
    // Acquire BEFORE checking alloc_dir existence — otherwise a racing
    // allocator can create the directory + drop a record between our
    // check and our scan, and we'd return 0 while a real record exists.
    let _lock = PoolLock::acquire(repo_dir)?;
    let alloc_dir = allocated_dir(repo_dir);
    if !alloc_dir.exists() {
        return Ok(0);
    }

    let mut processed = 0usize;
    let mut scanned = 0usize;
    for entry in std::fs::read_dir(&alloc_dir)? {
        let entry = entry?;
        let path = entry.path();
        // Skip the tempfiles write_allocation_record leaves on partial writes.
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if !name.ends_with(".json") || name.starts_with('.') {
            continue;
        }
        let record = match read_allocation_record(&path) {
            Ok(r) => r,
            Err(e) => {
                // Corrupt or schema-mismatched records are left in
                // place for manual inspection rather than silently
                // dropped. Surface them so operators see them.
                warn!(
                    target: "clone_pool::reclaim",
                    path = %path.display(),
                    error = %e,
                    "reclaim_in: corrupt allocation record"
                );
                return Err(e.into());
            }
        };
        scanned += 1;
        // Only touch records whose destination is under `scope`: the
        // caller vouches for that subtree and no other.
        if !record.dest_path.is_absolute()
            || path != allocation_record_path(repo_dir, &record.dest_path)
        {
            return Err(io::Error::other(format!(
                "ambiguous allocation record {}",
                path.display()
            ))
            .into());
        }
        if !record.dest_path.starts_with(&scope) {
            debug!(
                target: "clone_pool::reclaim",
                dest = %record.dest_path.display(),
                decision = "skip",
                reason = "out_of_scope",
                "reclaim_in: record skipped (dest_path outside scope)"
            );
            continue;
        }
        debug!(
            target: "clone_pool::reclaim",
            dest = %record.dest_path.display(),
            pid = record.pid,
            finished = record.finished,
            decision = "reclaim",
            "reclaim_in: reclaiming record in scope"
        );
        reclaim_one(repo_dir, &record)?;
        std::fs::remove_file(&path)?;
        processed += 1;
    }
    info!(
        target: "clone_pool::reclaim",
        scanned = scanned,
        reclaimed = processed,
        "reclaim_in: summary"
    );
    Ok(processed)
}

/// Git can discover a containing repository or follow a redirected worktree.
pub(super) fn check_worktree(path: &Path) -> io::Result<()> {
    if !path
        .join(".git")
        .symlink_metadata()
        .is_ok_and(|m| m.is_dir())
    {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("{} has no local .git directory", path.display()),
        ));
    }
    // Preserve whitespace in the path, including trailing newlines.
    use std::os::unix::ffi::OsStrExt;
    let root = run_git_logged(
        git_command()
            .args(["rev-parse", "--show-toplevel"])
            .current_dir(path),
        "rev-parse",
        Some(path),
    )?;
    if !root.status.success()
        || root.stdout.strip_suffix(b"\n") != Some(path.as_os_str().as_bytes())
    {
        return Err(io::Error::other(format!(
            "unexpected Git worktree at {}",
            path.display()
        )));
    }
    Ok(())
}

/// Force-clean a stranded clone at `record.dest_path` and rename it
/// into a fresh recycled slot under `<repo_dir>/clones/`.
///
/// Handles four states `dest` may be in:
///
/// - **Absent.** The owner crashed before materialization started (or
///   after a clean rename). Nothing to do.
/// - **Unfinished.** The record says the allocation or a `reuse_at`
///   did not finish. The directory is removed.
/// - **Finished without `.git`.** Remove the verified directory.
/// - **Finished with `.git`.** Verify the worktree, then recycle it
///   if cleanup succeeds or remove it if cleanup fails.
fn reclaim_one(repo_dir: &Path, record: &AllocationRecord) -> Result<(), CloneError> {
    let dest = &record.dest_path;
    if !record.validate(dest)? {
        return Ok(());
    }
    // An allocation or `reuse_at` that never finished may have stopped
    // anywhere in its git work, so nothing about the clone is vouched
    // for: scrap it rather than recycle it.
    if !record.finished {
        std::fs::remove_dir_all(dest)?;
        return Ok(());
    }
    // Without its own `.git`, git run in `dest` would find and reset
    // whatever repository encloses it; and it is no clone to recycle.
    if !dest_exists(&dest.join(".git"))? {
        std::fs::remove_dir_all(dest)?;
        return Ok(());
    }
    check_worktree(dest)?;
    // The caller vouched for an idle scope, so discard tracked edits
    // and dispose of the clone if any cleanup step fails.
    if sanitize_clone(dest).is_err() {
        std::fs::remove_dir_all(dest)?;
        return Ok(());
    }
    move_to_slot(dest, repo_dir)?;
    Ok(())
}
