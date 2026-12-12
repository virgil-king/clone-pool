//! Build and publish the bare mirror. Verify incoming history in quarantine
//! before exposing its packs to concurrent local clones.

use std::fs::File;
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use crate::{
    canonicalize_commit, git_command, git_output, has_commit, ls_remote_branch, mirror_dir,
    ref_exists_at, reftxn, resolve_commit, run_git, run_git_logged, source_repo, unique_suffix,
    unresolvable, CloneError, PoolLock,
};

/// Read the pool source repo's `origin` remote URL. Used by the push
/// primitives so the pool knows where upstream lives without callers
/// passing it.
pub(super) fn template_origin_url(repo_dir: &Path) -> io::Result<String> {
    let source = source_repo(repo_dir);
    git_output(&source, &["config", "--get", "remote.origin.url"]).map_err(|e| {
        io::Error::other(format!(
            "pool source {} has no origin remote: {e}",
            source.display()
        ))
    })
}

/// Leading `git` arguments for every fetch into the mirror: land what
/// arrives as one pack, never as loose objects. git writes a pack under a
/// temporary name and renames it only once complete, so an interrupted
/// fetch — a full disk, a killed process — leaves nothing behind. Loose
/// objects are written one at a time, commits first, so the same
/// interruption would leave a commit whose tree or blobs never arrived: a
/// commit the mirror appears to hold but cannot walk.
const PACK_ONLY: [&str; 4] = ["-c", "fetch.unpackLimit=1", "-c", "transfer.unpackLimit=1"];

/// Single-SHA fetch from upstream into `dir` so the ancestry check can
/// reason about a commit that's currently only known upstream. Lands the
/// object as a reachable object in `dir`'s store; creates no branch ref
/// and writes no `FETCH_HEAD`.
pub(super) fn fetch_sha_into(dir: &Path, upstream_url: &str, sha: &str) -> io::Result<()> {
    // `git fetch <url> <sha>` requires the server to permit fetching
    // arbitrary SHAs (uploadpack.allowAnySHA1InWant or allowReachable).
    // For local-path remotes (the common test fixture) it always works;
    // for remote servers, allowReachableSHA1InWant=true is the default.
    //
    // `--no-write-fetch-head`: a by-explicit-sha object-materialization fetch.
    // Callers resolve the object by its known sha, never via FETCH_HEAD, so
    // suppressing the FETCH_HEAD write keeps this (often lock-free) fetch from
    // racing any concurrent writer in the same repo that reads or writes
    // FETCH_HEAD.
    quarantined_fetch(
        dir,
        &["--no-tags", "--no-write-fetch-head", upstream_url, sha],
        &[sha],
    )
}

/// Deepen `source` in place if it is shallow, so a later object transfer
/// out of it carries full ancestry rather than stopping at a shallow
/// boundary — callers never need to run git themselves to make their
/// clone complete first.
///
/// Asks git directly (`git rev-parse --is-shallow-repository`) rather than
/// probing for a `shallow` file by hand: that file can live at different
/// paths depending on whether `source` is bare, non-bare, or a linked
/// worktree, and a non-bare working tree that happens to contain an
/// unrelated file or directory literally named `shallow` would otherwise
/// false-positive.
///
/// Errors if `source` is shallow and cannot be deepened (e.g. it has no
/// reachable `origin`), or is *still* shallow after deepening: a successful
/// `fetch --unshallow` only completes `source` when its own `origin` is
/// complete, and a shallow origin leaves it bounded by that origin's own
/// boundary. Proceeding in either case would silently hand a later import
/// a partial history, which is exactly what this function exists to
/// prevent.
///
/// This performs a full-history fetch against `source`'s own `origin`
/// when `source` is shallow, so callers must run it *before* taking any
/// lock that must never be held across network I/O.
pub(super) fn ensure_source_complete(source: &Path) -> io::Result<()> {
    let is_shallow = git_output(source, &["rev-parse", "--is-shallow-repository"])?;
    if is_shallow.trim() != "true" {
        return Ok(());
    }
    run_git(source, &["fetch", "--unshallow", "--no-tags", "origin"]).map_err(|e| {
        io::Error::other(format!(
            "{source:?} is shallow and could not be deepened via its origin remote, \
             so it cannot be imported completely: {e}"
        ))
    })?;
    let still_shallow = git_output(source, &["rev-parse", "--is-shallow-repository"])?;
    if still_shallow.trim() == "true" {
        return Err(io::Error::other(format!(
            "{source:?} is still shallow after deepening via its origin remote — that \
             origin is itself shallow — so it cannot be imported completely"
        )));
    }
    Ok(())
}

/// Bring `sha` and its full ancestry from `source` into `mirror` — or, if
/// `source` cannot supply all of it, nothing at all.
///
/// Callers arrange for `source` to be complete first (see
/// [`ensure_source_complete`]), but a source can be incomplete in ways no
/// shallow probe sees, and a fetch of a bare sha updates no ref, so git's
/// own connectivity check does not run. So the fetch goes through
/// [`quarantined_fetch`] with verification: the history is walked in the
/// quarantine, and a refused import leaves nothing behind.
///
/// That keeps the mirror's invariant: every object in it arrived with its
/// whole history, so a sha the mirror holds is complete. It rests on:
///
/// - Every fetch clone-pool makes into the mirror going through
///   [`quarantined_fetch`], which lands nothing partially and walks every
///   fetched history — from callers' clones and from origin alike, since an
///   origin can be complete on one branch and shallow on another. The one
///   exception is the mirror's first fetch, into a directory no one can see
///   until it is published, which git checks for connectivity itself.
/// - Nothing else writing into the store. The mirror has no working tree,
///   and every clone has an object store of its own.
pub(super) fn import_sha(mirror: &Path, source: &Path, sha: &str) -> io::Result<()> {
    let source_str = source
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 source path"))?;
    quarantined_fetch(
        mirror,
        &["--no-tags", "--no-write-fetch-head", source_str, sha],
        &[sha],
    )
    .map_err(|e| {
        io::Error::other(format!(
            "importing {sha} from {source:?} failed, and nothing was imported: {e}"
        ))
    })
}

/// `objects` as one entry of `GIT_ALTERNATE_OBJECT_DIRECTORIES`: that
/// variable is a `:`-separated list, so the path is written in git's
/// C-style double quotes, which git reads back as a single entry whatever
/// it contains.
pub(super) fn alternates_value(objects: &Path) -> io::Result<String> {
    let path = objects
        .to_str()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "non-UTF8 object store path"))?;
    Ok(format!(
        "\"{}\"",
        path.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

/// Run `git fetch <fetch_args>` into `repo` so that nothing reaches its
/// object store until the whole fetch has.
///
/// The fetch lands in a quarantine — a fresh directory under
/// `<common-dir>/clone-pool-incoming/`, outside the object store, with the
/// store as a read-only alternate — as a single pack ([`PACK_ONLY`]). The
/// history of every sha in `verify` — the tips the fetch was for — is then
/// walked (down to anything a ref already reaches, `--not --all`) and must
/// be complete: no source, origin included, is taken to be complete on
/// trust. Callers fetch by those same ids, so what lands is exactly what
/// was walked. Only then do the
/// new objects move into the store, by atomic renames, each pack's index
/// last — the way git's receive-pack quarantines a push. Two things follow:
///
/// - A fetch that fails, is refused, or is killed partway leaves nothing in
///   the store: no commit whose tree or blobs never arrived.
/// - The store never holds a file that is still being written. Fresh
///   clones copy it with hardlinks while other work runs, and a temporary
///   pack or index changing mid-copy fails the clone.
///
/// The quarantine is removed however the call ends; one left by a process
/// that died is swept by the next call ([`sweep_stale_quarantines`]).
pub(super) fn quarantined_fetch(
    repo: &Path,
    fetch_args: &[&str],
    verify: &[&str],
) -> io::Result<()> {
    // Absolute, so the paths handed to git below do not depend on the
    // directory it runs in.
    let repo = &std::path::absolute(repo)?;
    // The shared store and common directory, not the git directory: in a
    // linked worktree the git directory holds no object store of its own.
    // `rev-parse` may print these relative to `repo`.
    let git_path = |args: &[&str]| -> io::Result<PathBuf> {
        let path = PathBuf::from(git_output(repo, args)?);
        Ok(if path.is_absolute() {
            path
        } else {
            repo.join(path)
        })
    };
    let objects = git_path(&["rev-parse", "--git-path", "objects"])?;
    let root = git_path(&["rev-parse", "--git-common-dir"])?.join("clone-pool-incoming");
    std::fs::create_dir_all(&root)?;
    sweep_stale_quarantines(&root);
    let quarantine = Quarantine::create(&root)?;
    let alternates = alternates_value(&objects)?;
    let run = |args: &[&str], operation: &'static str| -> io::Result<()> {
        let out = run_git_logged(
            git_command()
                .args(args)
                .current_dir(repo)
                .env("GIT_OBJECT_DIRECTORY", &quarantine.dir)
                .env("GIT_ALTERNATE_OBJECT_DIRECTORIES", &alternates),
            operation,
            Some(repo),
        )?;
        if out.status.success() {
            Ok(())
        } else {
            Err(io::Error::other(format!(
                "git {args:?} in quarantine for {repo:?} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )))
        }
    };
    let mut args = PACK_ONLY.to_vec();
    args.push("fetch");
    args.extend_from_slice(fetch_args);
    run(&args, "fetch")?;
    let mut walk = vec!["rev-list", "--objects", "--quiet"];
    walk.extend_from_slice(verify);
    walk.extend(["--not", "--all"]);
    run(&walk, "rev_list").map_err(|e| {
        io::Error::other(format!(
            "the history fetched for {verify:?} is incomplete, so nothing was landed: {e}"
        ))
    })?;
    migrate_quarantined_objects(&quarantine.dir, &objects)
}

/// A quarantine directory owned by this process: its `owner.lock` is held
/// with `flock` for as long as the value lives, and the directory is
/// removed when it is dropped. The lock lets [`sweep_stale_quarantines`]
/// tell a quarantine still in use from one whose owner died.
pub(super) struct Quarantine {
    pub(super) dir: PathBuf,
    _owner: File,
}

impl Quarantine {
    /// Create one under `root`. The lock file is created under a temporary
    /// name, locked, and only then renamed to `owner.lock` — a lock belongs
    /// to the file, which a rename keeps — so every `owner.lock` a sweep can
    /// find is locked from the moment it appears.
    pub(super) fn create(root: &Path) -> io::Result<Self> {
        let dir = root.join(unique_suffix());
        std::fs::create_dir_all(dir.join("pack"))?;
        let quarantine = |dir: &Path| -> io::Result<File> {
            let staging = dir.join("owner.lock.tmp");
            let owner = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&staging)?;
            // SAFETY: flock on a file descriptor this function owns.
            if unsafe { libc::flock(owner.as_raw_fd(), libc::LOCK_EX) } != 0 {
                return Err(io::Error::last_os_error());
            }
            std::fs::rename(&staging, dir.join("owner.lock"))?;
            Ok(owner)
        };
        match quarantine(&dir) {
            Ok(owner) => Ok(Self { dir, _owner: owner }),
            Err(e) => {
                let _ = std::fs::remove_dir_all(&dir);
                Err(e)
            }
        }
    }
}

impl Drop for Quarantine {
    fn drop(&mut self) {
        remove_quarantine(&self.dir);
    }
}

/// Remove a quarantine directory with its `owner.lock` last: a crash
/// partway through then leaves the lock in place, so the remains are still
/// a quarantine the next sweep can reclaim rather than an unmarked
/// directory no sweep will touch.
fn remove_quarantine(dir: &Path) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.filter_map(|e| e.ok()) {
            let path = entry.path();
            if entry.file_name() == "owner.lock" {
                continue;
            }
            if path.is_dir() {
                let _ = std::fs::remove_dir_all(&path);
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    let _ = std::fs::remove_file(dir.join("owner.lock"));
    let _ = std::fs::remove_dir(dir);
}

#[cfg(test)]
impl Quarantine {
    /// The directory and the lock-holding handle, without removing the
    /// directory — as a crashed owner leaves it.
    pub(super) fn into_parts(self) -> (PathBuf, File) {
        let me = std::mem::ManuallyDrop::new(self);
        // SAFETY: `me` is never dropped, so each field is read exactly once.
        unsafe { (std::ptr::read(&me.dir), std::ptr::read(&me._owner)) }
    }
}

/// Remove every quarantine under `root` whose owner is gone: its
/// `owner.lock` can be locked, so no live process holds it. An `owner.lock`
/// is locked from the moment it appears (see [`Quarantine::create`]), so a
/// live quarantine is never mistaken for a dead one; one with no
/// `owner.lock` yet is left alone. Best-effort — a quarantine is invisible
/// to git, so one left behind costs disk only.
pub(super) fn sweep_stale_quarantines(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.filter_map(|e| e.ok()) {
        let dir = entry.path();
        let Ok(owner) = std::fs::OpenOptions::new()
            .write(true)
            .open(dir.join("owner.lock"))
        else {
            continue;
        };
        // SAFETY: flock on a file descriptor this function owns.
        if unsafe { libc::flock(owner.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
            remove_quarantine(&dir);
        }
    }
}

/// Move every object a quarantine received into `objects`: packs (each
/// `.idx` last, since git discovers a pack by its index) and any loose
/// objects. Each move is [`move_no_replace`], so a file already in the
/// store — same name, therefore same content — is never swapped for a new
/// inode that a concurrent hardlink copy of the store would reject.
fn migrate_quarantined_objects(incoming: &Path, objects: &Path) -> io::Result<()> {
    let mut pack_files: Vec<PathBuf> = std::fs::read_dir(incoming.join("pack"))?
        .map(|e| e.map(|e| e.path()))
        .collect::<io::Result<_>>()?;
    pack_files.sort_by_key(|p| p.extension().is_some_and(|x| x == "idx"));
    let pack_dir = objects.join("pack");
    std::fs::create_dir_all(&pack_dir)?;
    for from in pack_files {
        if let Some(name) = from.file_name() {
            move_no_replace(&from, &pack_dir.join(name))?;
        }
    }
    for entry in std::fs::read_dir(incoming)? {
        let entry = entry?;
        let fan = entry.file_name();
        let fan = fan.to_string_lossy();
        if fan.len() != 2 || !fan.bytes().all(|b| b.is_ascii_hexdigit()) {
            continue;
        }
        let dest = objects.join(&*fan);
        std::fs::create_dir_all(&dest)?;
        for obj in std::fs::read_dir(entry.path())? {
            let obj = obj?;
            move_no_replace(&obj.path(), &dest.join(obj.file_name()))?;
        }
    }
    Ok(())
}

/// Move `from` to `to` unless `to` already exists, never replacing it: a
/// hard link (which fails if `to` exists) and then removal of `from`. A
/// `to` that already exists is taken as done — object and pack names follow
/// their content. A plain rename would atomically swap an existing `to` for
/// a new inode, and a concurrent clone that had just hardlinked the old one
/// would then fail its "hardlink different from source" check.
///
/// On a filesystem without hard links this falls back to a rename of a
/// target that does not yet exist. The replace race returns there, but so
/// does its only victim's immunity: without hard links, `git clone --local`
/// copies the store instead of linking it, and a copy cannot be invalidated
/// by a later replace.
fn move_no_replace(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::hard_link(from, to) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::Unsupported | io::ErrorKind::PermissionDenied
            ) =>
        {
            if !to.exists() {
                return std::fs::rename(from, to);
            }
        }
        Err(e) => return Err(e),
    }
    std::fs::remove_file(from)
}

/// `git init --bare <dest>`. Used by [`build_mirror`] to create the mirror.
fn git_init_bare(dest: &Path) -> io::Result<()> {
    let out = git_command().args(["init", "--bare"]).arg(dest).output()?;
    if !out.status.success() {
        return Err(io::Error::other(format!(
            "git init --bare {:?} failed: {}",
            dest,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(())
}

/// The `receive.hideRefs` value that makes the mirror refuse ref updates:
/// it hides every ref under `refs/` from `git receive-pack`, which rejects
/// an update to a hidden ref.
const HIDE_ALL_REFS: &str = "refs";

/// The `receive.maxInputSize` that makes the mirror refuse pushed objects:
/// receive-pack aborts the unpack of any pack larger than one byte, before
/// its own quarantine is migrated into the object store. Hidden refs alone
/// do not stop that migration on git before 2.36.
const MAX_PUSH_INPUT: &str = "1";

/// Make the mirror refuse every push, so a `git push` run in a clone —
/// whose `origin` is the mirror — fails instead of writing objects that skip
/// the quarantine or moving a branch label or `HEAD`. clone-pool itself only
/// fetches into the mirror and never pushes to it, so nothing of its own is
/// refused. `docs/design.md` ("Present means complete") says why this is
/// config rather than a `pre-receive` hook.
///
/// Idempotent: each setting is written only when the mirror's local config
/// lacks it, so a mirror built without them gets them on the next call.
/// Callers hold the pool lock, so two writers never race on the config
/// file's lock.
pub(super) fn refuse_pushes(mirror: &Path) -> io::Result<()> {
    // Multi-valued, and git takes the last entry that matches a ref, so
    // `refs` hides everything only as the last entry; `--add` appends it.
    if local_config_values(mirror, "receive.hideRefs")?.last() != Some(&HIDE_ALL_REFS.to_string()) {
        run_git(
            mirror,
            &[
                "config",
                "--local",
                "--add",
                "receive.hideRefs",
                HIDE_ALL_REFS,
            ],
        )?;
    }
    // Single-valued: the last entry is the one git uses.
    if local_config_values(mirror, "receive.maxInputSize")?.last()
        != Some(&MAX_PUSH_INPUT.to_string())
    {
        run_git(
            mirror,
            &[
                "config",
                "--local",
                "--replace-all",
                "receive.maxInputSize",
                MAX_PUSH_INPUT,
            ],
        )?;
    }
    Ok(())
}

/// Every value `key` has in `repo`'s own config file, in order; empty when
/// the key is unset.
fn local_config_values(repo: &Path, key: &str) -> io::Result<Vec<String>> {
    let out = git_command()
        .current_dir(repo)
        .args(["config", "--local", "--get-all", key])
        .output()
        .map_err(|e| io::Error::new(e.kind(), format!("git config in {}: {e}", repo.display())))?;
    // Exit 1 means the key is unset; anything else non-zero is an error.
    if !out.status.success() && out.status.code() != Some(1) {
        return Err(io::Error::other(format!(
            "git config --get-all {key} in {} failed: {}",
            repo.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::to_string)
        .collect())
}

/// Resolve `branch` to upstream's current tip and make sure the mirror
/// holds that commit. Returns the tip's SHA.
///
/// The answer always comes from `origin` (`ls-remote`), never from the
/// mirror's own `refs/heads/<branch>`: that label is bookkeeping the pool
/// keeps present but not current, so reading it back after upstream moves
/// would report a stale tip as if it were live. A branch that no longer
/// exists upstream is therefore an error, not its last recorded tip.
///
/// The tip is fetched by sha only when the mirror lacks it, and the label
/// is created at it under a compare-and-swap ([`reftxn::create_ref`]) only
/// when absent. Nothing is carried between those steps in repo-wide state,
/// so two calls racing on *different* branches cannot hand each other's
/// commit to the wrong ref. Takes no lock: callers must not hold the pool
/// or retain lock across this network round-trip.
///
/// The mirror (`<repo_dir>/pool.git/`) must already exist. For first-time
/// mirror creation use [`ensure_pool_mirror`].
pub(super) fn ensure_branch(repo_dir: &Path, branch: &str) -> Result<String, CloneError> {
    let source = source_repo(repo_dir);
    let upstream_url = template_origin_url(repo_dir)?;
    let oid = ls_remote_branch(&upstream_url, branch)?.ok_or_else(|| {
        unresolvable(
            &source,
            branch,
            &[format!(
                "ls-remote against origin ({upstream_url}) found no refs/heads/{branch}"
            )],
        )
    })?;
    // The mirror is non-shallow by design (every commit a slot is cloned
    // at must carry its full history), so the tip is fetched at full depth.
    if !has_commit(&source, &oid)? {
        fetch_sha_into(&source, &upstream_url, &oid)?;
    }
    let label = format!("refs/heads/{branch}");
    if !ref_exists_at(&source, &label)? {
        // Losing this race to another writer is fine: the label is
        // bookkeeping, and the answer below is upstream's, not the label's.
        reftxn::create_ref(&source, &label, &oid)?;
    }
    Ok(oid)
}

/// Build the mirror at `dest` (a bare `pool.git`): `git init --bare`,
/// `gc.auto=0` and `maintenance.auto=false` (so no automatic repack or
/// maintenance rewrites files fresh clones are hard-linking), the push
/// refusal ([`refuse_pushes`]), an `origin`
/// remote, a **non-shallow** fetch of
/// `branch`, and the branch landed as both `refs/remotes/origin/<branch>`
/// (the tracking ref the pool keeps present-but-not-current) and
/// `refs/heads/<branch>` + `HEAD` (so a local `git clone` of this bare
/// mirror copies the objects and checks out the tip). `dest` must not
/// already exist.
fn build_mirror(dest: &Path, source_url: &str, branch: &str) -> Result<(), CloneError> {
    git_init_bare(dest)?;
    // Disable auto-gc up front — before any object lands — so the mirror is
    // never repacked out from under a borrowing slot.
    run_git(dest, &["config", "gc.auto", "0"])?;
    // Nor any other automatic maintenance: it writes working files inside
    // the object store, which fresh clones copy with hardlinks while other
    // work runs, and a file appearing or changing mid-copy fails the clone.
    run_git(dest, &["config", "maintenance.auto", "false"])?;
    // Refuse pushes from clones before any clone can exist.
    refuse_pushes(dest)?;
    run_git(dest, &["remote", "add", "origin", source_url])?;
    // Non-shallow fetch: lands the objects + `refs/remotes/origin/<branch>`
    // via origin's default tracking refspec; the tip is read from that ref,
    // never from `FETCH_HEAD`, which is not written: no fetch into the
    // mirror leaves one.
    let mut fetch = PACK_ONLY.to_vec();
    fetch.extend([
        "fetch",
        "--no-tags",
        "--no-write-fetch-head",
        "origin",
        branch,
    ]);
    run_git(dest, &fetch)?;
    let tip = resolve_commit(dest, &format!("refs/remotes/origin/{branch}"))?;
    run_git(dest, &["update-ref", &format!("refs/heads/{branch}"), &tip])?;
    run_git(
        dest,
        &["symbolic-ref", "HEAD", &format!("refs/heads/{branch}")],
    )?;
    Ok(())
}

/// Refuse a pool directory in clone-pool's legacy two-repo layout — one
/// holding a `template/` checkout or a `retained.git/` retain repo. This
/// version does not read that layout: building a mirror beside it would
/// strand whatever its retain repo holds and leave its `tip-*` worktrees
/// behind. Local and cheap, so `init` runs it before anything touches the
/// network.
pub(super) fn refuse_legacy_layout(repo_dir: &Path) -> Result<(), CloneError> {
    for legacy in ["template", "retained.git"] {
        let path = repo_dir.join(legacy);
        if path.exists() {
            return Err(CloneError::Other(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} is a pool in clone-pool's legacy two-repo layout (found {}), which \
                     this version does not read. Delete {} — discarding anything its \
                     retain repo holds — and run init again to rebuild it.",
                    repo_dir.display(),
                    path.display(),
                    repo_dir.display(),
                ),
            )));
        }
    }
    Ok(())
}

/// Ensure the mirror inside `repo_dir` exists and tracks `branch`,
/// non-shallow: builds `<repo_dir>/pool.git/` (see [`build_mirror`]) if
/// absent. Idempotent — a present mirror just has `branch` ensured.
/// Returns the branch's resolved SHA.
///
/// The mirror is built into a temp dir and atomically renamed into place,
/// so a crash mid-build never leaves a half-formed `pool.git/` that a
/// probe would mistake for a ready pool.
pub(super) fn ensure_pool_mirror(
    repo_dir: &Path,
    source_url: &str,
    branch: &str,
) -> Result<String, CloneError> {
    let mirror = mirror_dir(repo_dir);
    if !mirror.is_dir() {
        // Serialize under the pool lock: the build-into-tmp + publish rename
        // must not race a concurrent initializer sharing `pool.git.tmp`.
        std::fs::create_dir_all(repo_dir)?;
        let _lock = PoolLock::acquire(repo_dir)?;
        // Re-probe under the lock — a racer may have published the mirror
        // while we waited for it, in which case fall through to the
        // existing-mirror path below, outside the lock.
        if !mirror.is_dir() {
            let tmp = repo_dir.join("pool.git.tmp");
            if tmp.exists() {
                std::fs::remove_dir_all(&tmp)?;
            }
            build_mirror(&tmp, source_url, branch)?;
            std::fs::rename(&tmp, &mirror)?;
            // Local-only: the build just set this branch, and the pool lock
            // is still held, so nothing here may reach for origin.
            return canonicalize_commit(&mirror, branch).map_err(CloneError::from);
        }
    }
    // An existing mirror: report upstream's current tip. `ensure_branch`
    // does network I/O, so it runs with no lock held.
    ensure_branch(repo_dir, branch)
}
