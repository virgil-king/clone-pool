//! File lock guards. Pool and retain locks never nest.
//! Session publication takes the pool lock before the session lock.

use std::fs::File;
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use tracing::{debug, info, warn};

/// Lock file: `<repo_dir>/lock`. flock target for serializing mutators.
pub(super) fn lock_path(repo_dir: &Path) -> PathBuf {
    repo_dir.join("lock")
}

/// Retain-namespace lock file: `<repo_dir>/retained.lock`. flock target
/// that serializes operations on retain namespaces — [`crate::retain_commits`],
/// [`crate::retain_borrowed`] and [`crate::drop_retained_refs`]. A drop reads a
/// namespace's refs and then deletes what it read, and git's per-ref transactions keep
/// each write atomic but cannot order a ref added between the read and the
/// write. The merged ledger ([`crate::record_merged`]) does not take it: ledger
/// entries are named by their own sha, written once and never dropped, so
/// no namespace operation can observe or remove them.
///
/// Deliberately distinct from [`lock_path`]: retain operations run
/// *without* the pool lock so they can overlap [`crate::allocate_from`]'s lock-free
/// finishing phase. The two are never held together (see [`PoolLock`]).
fn retain_lock_path(repo_dir: &Path) -> PathBuf {
    repo_dir.join("retained.lock")
}

/// RAII exclusive `flock(2)` lock on a single lock file.
///
/// The pool variant ([`PoolLock::acquire`]) is taken by [`crate::allocate_from`],
/// [`crate::release_locked`], and [`crate::clean_clones`] to serialize their scan-and-rename
/// work; the retain variant ([`PoolLock::acquire_retain`]) serializes
/// operations on retain namespaces. They lock different files, and no code
/// holds one while taking the other, so the pair cannot deadlock. Advisory
/// locking — same-host only, not NFS-safe. Drop releases it with an
/// explicit `LOCK_UN` (see the `Drop` impl for why closing the file is not
/// enough). A process that dies while holding it releases it too, because
/// the kernel closes its descriptors.
pub(super) struct PoolLock {
    file: File,
}

impl PoolLock {
    /// Acquire the pool lock for `repo_dir`. Blocks until available.
    /// Creates the directory and `lock` file if needed.
    pub(super) fn acquire(repo_dir: &Path) -> io::Result<Self> {
        debug!(
            target: "clone_pool::lock",
            repo_dir = %repo_dir.display(),
            "PoolLock: acquiring flock"
        );
        std::fs::create_dir_all(repo_dir)?;
        let lock = Self::acquire_file(&lock_path(repo_dir), "pool")?;
        debug!(target: "clone_pool::lock", "PoolLock: flock acquired");
        Ok(lock)
    }

    /// Acquire the retain-repo lock for `repo_dir`. Blocks until
    /// available. Creates the directory and `retained.lock` file if
    /// needed. Held only across local structural mutations of the
    /// retain repo — never across network I/O.
    pub(super) fn acquire_retain(repo_dir: &Path) -> io::Result<Self> {
        debug!(
            target: "clone_pool::lock",
            repo_dir = %repo_dir.display(),
            "PoolLock: acquiring retain flock"
        );
        std::fs::create_dir_all(repo_dir)?;
        let lock = Self::acquire_file(&retain_lock_path(repo_dir), "retain")?;
        debug!(target: "clone_pool::lock", "PoolLock: retain flock acquired");
        Ok(lock)
    }

    /// Lock a stable sibling of the replaceable index. When nested,
    /// always acquire the pool lock first.
    pub(super) fn acquire_session(state_file: &Path) -> io::Result<Self> {
        debug!(
            target: "clone_pool::lock",
            state_file = %state_file.display(),
            "PoolLock: acquiring session flock"
        );
        if let Some(parent) = state_file.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let lock = Self::acquire_file(&state_file.with_extension("lock"), "session")?;
        debug!(target: "clone_pool::lock", "PoolLock: session flock acquired");
        Ok(lock)
    }

    /// Open (creating if needed) `lock_file` and take an exclusive
    /// advisory `flock`, blocking until granted. Emits a `warn!` if the
    /// blocking `flock(2)` call takes longer than the warn-threshold so
    /// an operator scanning the log can spot a stuck lock.
    fn acquire_file(lock_file: &Path, lock_type: &str) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_file)?;
        // `flock(LOCK_EX)` blocks indefinitely; we can't time it from the
        // outside without spawning a thread. Monotonic-clock around the
        // call so a slow lock acquisition leaves a visible breadcrumb
        // after the fact rather than disappearing into a silent park.
        let start = std::time::Instant::now();
        // SAFETY: `file` owns the fd for the call's duration.
        let ret = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if ret != 0 {
            let err = io::Error::last_os_error();
            warn!(
                target: "clone_pool::lock",
                lock_type,
                lock_file = %lock_file.display(),
                error = %err,
                "PoolLock: flock failed"
            );
            return Err(err);
        }
        let elapsed = start.elapsed();
        let elapsed_ms = elapsed.as_millis() as u64;
        // Graduated reporting: a sub-second grab is routine (debug), a
        // multi-second wait means real contention (info), and the
        // existing slow-path threshold stays a warn so an operator
        // scanning for stuck locks still sees it.
        if elapsed.as_secs() >= 5 {
            warn!(
                target: "clone_pool::lock",
                lock_type,
                lock_file = %lock_file.display(),
                elapsed_ms,
                elapsed_secs = elapsed.as_secs(),
                "PoolLock: flock acquisition was slow"
            );
        } else if elapsed.as_secs() >= 1 {
            info!(
                target: "clone_pool::lock",
                lock_type,
                lock_file = %lock_file.display(),
                elapsed_ms,
                "PoolLock: flock acquired after contention"
            );
        } else {
            debug!(
                target: "clone_pool::lock",
                lock_type,
                lock_file = %lock_file.display(),
                elapsed_ms,
                "PoolLock: flock acquired"
            );
        }
        Ok(Self { file })
    }
}

impl Drop for PoolLock {
    /// Unlock explicitly instead of relying on the close. A `flock` lock
    /// belongs to the open file description, not to one descriptor. A
    /// `git` child that another thread forks while this handle is open
    /// gets a copy of the descriptor and keeps it until it execs, so
    /// closing only our copy would leave the lock held through that
    /// window. `LOCK_UN` releases it for every copy at once.
    fn drop(&mut self) {
        // SAFETY: `self.file` owns the fd for the call's duration.
        unsafe { libc::flock(self.file.as_raw_fd(), libc::LOCK_UN) };
    }
}
