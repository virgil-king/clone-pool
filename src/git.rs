//! Git subprocess execution, timing, diagnostics and read-only probes.
//! Commands start with the repository environment cleared by git_env.

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use tracing::{debug, warn};

use crate::{git_command, Status};

/// True iff a git working tree has zero modifications (tracked or untracked).
pub(super) fn is_clean(dir: &Path) -> io::Result<bool> {
    let output = git_command()
        .args(["status", "--porcelain"])
        .current_dir(dir)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git status in {} failed: {}",
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(output.stdout.is_empty())
}

/// First word of `args` — the git subcommand — used as the `operation`
/// field on subprocess timing events so a trace can be filtered by git
/// op (`fetch`, `clone`, `ls_remote`, …) without parsing the full arg
/// vector. Sub-subcommands like `ls-remote` are normalized to
/// underscore form for a stable field vocabulary.
fn git_operation(args: &[&str]) -> &'static str {
    match args.first().copied() {
        Some("fetch") => "fetch",
        Some("clone") => "clone",
        Some("ls-remote") => "ls_remote",
        Some("push") => "push",
        Some("rev-parse") => "rev_parse",
        Some("merge-base") => "merge_base",
        Some("status") => "status",
        Some("config") => "config",
        Some("for-each-ref") => "for_each_ref",
        Some("update-ref") => "update_ref",
        Some("branch") => "branch",
        Some("reset") => "reset",
        Some("clean") => "clean",
        Some("checkout") => "checkout",
        Some("init") => "init",
        Some("fsck") => "fsck",
        Some("worktree") => "worktree",
        _ => "git",
    }
}

/// A short, single-line excerpt of subprocess stderr suitable for a log
/// field — last non-empty line, truncated — so a failing git op leaves a
/// human-readable cause in the trace without dumping the full (possibly
/// large) stderr stream.
pub(super) fn stderr_excerpt(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr);
    let line = text
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    if line.chars().count() > 200 {
        let truncated: String = line.chars().take(200).collect();
        format!("{truncated}…")
    } else {
        line.to_string()
    }
}

/// Run a prepared `git` [`Command`], measure wall-clock duration, and emit
/// the standard `clone_pool::git` subprocess timing event — `debug!` on a
/// zero exit, `warn!` (with a `stderr` excerpt) on any non-zero exit — then
/// hand the raw [`std::process::Output`] back to the caller for its own error mapping.
///
/// This is the single place the subprocess timing/outcome breadcrumb is
/// produced, so every git call site shares one field vocabulary
/// (`operation`, `exit_code`, `elapsed_ms`, and `dir` when one applies)
/// and one failed subprocess produces exactly one warn at this layer.
/// `operation` is the [`git_operation`] label; `dir` is the working
/// directory to record (`None` for remote-only ops like `clone` and
/// `ls-remote` that run without `current_dir`).
pub(super) fn run_git_logged(
    cmd: &mut Command,
    operation: &'static str,
    dir: Option<&Path>,
) -> io::Result<std::process::Output> {
    let start = std::time::Instant::now();
    let output = cmd.output()?;
    let elapsed_ms = start.elapsed().as_millis() as u64;
    let dir_field = dir.map(|d| d.display().to_string());
    if !output.status.success() {
        warn!(
            target: "clone_pool::git",
            operation,
            exit_code = output.status.code().unwrap_or(-1),
            elapsed_ms,
            dir = dir_field.as_deref(),
            stderr = %stderr_excerpt(&output.stderr),
            "git subprocess exited non-zero"
        );
    } else {
        debug!(
            target: "clone_pool::git",
            operation,
            exit_code = 0,
            elapsed_ms,
            dir = dir_field.as_deref(),
            "git subprocess completed"
        );
    }
    Ok(output)
}

pub(super) fn run_git(dir: &Path, args: &[&str]) -> io::Result<()> {
    let operation = git_operation(args);
    let output = run_git_logged(
        git_command().args(args).current_dir(dir),
        operation,
        Some(dir),
    )?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git {:?} in {} failed: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(())
}

pub(super) fn git_output(dir: &Path, args: &[&str]) -> io::Result<String> {
    let operation = git_operation(args);
    let output = run_git_logged(
        git_command().args(args).current_dir(dir),
        operation,
        Some(dir),
    )?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git {:?} in {} failed: {}",
            args,
            dir.display(),
            String::from_utf8_lossy(&output.stderr)
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// `git merge-base --is-ancestor` in `dir`. Returns `true` if `ancestor`
/// is an ancestor of `descendant`. Both must be reachable in `dir`.
pub(super) fn is_ancestor_in(dir: &Path, ancestor: &str, descendant: &str) -> io::Result<bool> {
    let status = git_command()
        .args(["merge-base", "--is-ancestor", ancestor, descendant])
        .current_dir(dir)
        .status()?;
    match status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        Some(c) => Err(io::Error::other(format!(
            "git merge-base --is-ancestor in {} exited {c}",
            dir.display()
        ))),
        None => Err(io::Error::other(format!(
            "git merge-base --is-ancestor in {} terminated by signal",
            dir.display()
        ))),
    }
}

/// Check if a commit exists in a repo.
///
/// Shells out to `git cat-file -e <commit>`. Exit semantics:
/// - exit 0 → `Ok(true)` (commit is present)
/// - exit 1 → `Ok(false)` (commit is genuinely absent from the object DB)
/// - any other non-success exit (e.g., not a git repo, permissions, signal) →
///   `Err(io::Error)` so callers can distinguish "absent" from "the probe
///   itself failed".
/// - fork/exec failure → `Err(io::Error)` via the `?` on `Command::output`.
///
/// Callers that intentionally want best-effort "treat any failure as absent"
/// semantics may apply `.unwrap_or(false)`; callers that need the retention
/// contract to fail loudly on a transient probe failure should use `?`.
pub(super) fn has_commit(dir: &Path, commit: impl AsRef<str>) -> io::Result<bool> {
    let commit = commit.as_ref();
    let output = git_command()
        .args(["cat-file", "-e", commit])
        .current_dir(dir)
        .output()?;
    if output.status.success() {
        return Ok(true);
    }
    // `git cat-file -e` exits 1 for "object does not exist" — that's a
    // genuine absence, not a probe failure. Anything else (typically 128 for
    // "not a git repository", or a signal) is an environmental error we
    // refuse to silently collapse into "absent".
    if output.status.code() == Some(1) {
        return Ok(false);
    }
    let err = io::Error::other(format!(
        "git cat-file -e {commit} in {} failed: status={:?} stderr={}",
        dir.display(),
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    ));
    warn!(
        target: "clone_pool::has_commit",
        dir = %dir.display(),
        commit = %commit,
        error = %err,
        "has_commit: probe failed (not exit-1)"
    );
    Err(err)
}

/// A `git` command for a probe that reads git's stderr as a signal (see
/// [`list_refs`]): every `GIT_TRACE*` variable is removed from its
/// environment and trace2 is switched off even where git's config switches
/// it on, since tracing writes to stderr and would otherwise make an
/// operator's `GIT_TRACE=1` look like an unreadable ref.
pub(super) fn git_untraced() -> Command {
    let mut cmd = git_command();
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("GIT_TRACE") {
            cmd.env_remove(key);
        }
    }
    // Trace2 can also be switched on in git's config (`trace2.normalTarget`
    // and friends); these variables override the config and turn it off.
    for key in ["GIT_TRACE2", "GIT_TRACE2_EVENT", "GIT_TRACE2_PERF"] {
        cmd.env(key, "0");
    }
    cmd
}

/// `git for-each-ref --format=<format> <prefix>` in `dir`, as one trimmed
/// line per ref.
///
/// A listing that git could not complete is an error, not a shorter list.
/// `for-each-ref` skips a ref it cannot read (a corrupt loose ref file, say)
/// with a warning on stderr and still exits 0, so an exit-code check alone
/// would hand callers a listing silently missing that ref — and a drop would
/// then report success over a ref it never deleted, or a probe report "not
/// held" for a sha a broken ref still names. Any stderr output therefore
/// fails the listing; its presence, not its wording, is what is checked, so
/// this does not depend on git's locale or message text. It runs with git's
/// tracing switched off ([`git_untraced`]), whose output would otherwise
/// land on the same stderr.
pub(super) fn list_refs(dir: &Path, format: &str, prefix: &str) -> io::Result<Vec<String>> {
    let out = git_untraced()
        .args(["for-each-ref", &format!("--format={format}"), prefix])
        .current_dir(dir)
        .output()?;
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() || !stderr.trim().is_empty() {
        return Err(io::Error::other(format!(
            "git for-each-ref {prefix} in {dir:?} did not list every ref: status={:?} \
             stderr={}",
            out.status,
            stderr.trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect())
}

/// Whether a ref under `prefix` in `dir` points directly at `sha`.
///
/// Retention is recorded by a ref *at* the sha (see [`crate::refname::wip_ref`] and
/// [`crate::refname::merged_ref`]), so this is the question retention can answer.
/// It lists every ref under `prefix` and compares each one's object name
/// against `sha` rather than walking any ref's history, so its cost is
/// proportional to the number of refs under `prefix` — not to the number of
/// commits any of them reach. Use it only for a namespace that stays
/// kept small (e.g. [`crate::refname::WIP_PREFIX`], which holds only what callers
/// have retained and not yet dropped); a namespace
/// that grows without bound (e.g. [`crate::refname::MERGED_PREFIX`], which never
/// prunes) needs the exact-name lookup [`ref_exists_at`] instead. `prefix`
/// is matched by `for-each-ref` as a literal ref-path prefix (a trailing
/// slash means "everything under this namespace").
///
/// Only a clean miss is `Ok(false)`. A probe that could not run — bad repo
/// config, an unreadable repo, a killed subprocess — returns `Err`, because
/// "we could not tell" must stay distinguishable from "it is gone": a
/// caller deciding whether work was lost needs to tell a permanent miss
/// from a retry.
pub(super) fn ref_exists_for(dir: &Path, sha: &str, prefix: &str) -> io::Result<bool> {
    Ok(list_refs(dir, "%(objectname)", prefix)?
        .iter()
        .any(|l| l == sha))
}

/// Whether `refname` — a fully-specified ref path, such as one built by
/// [`crate::refname::merged_ref`] or [`crate::refname::wip_ref`] — exists in `dir`.
///
/// Unlike [`ref_exists_for`], this names the one ref it is asking about
/// instead of listing a namespace: a direct lookup whose cost does not grow
/// with the number of refs anywhere in `dir`, so it is the right primitive
/// for an unbounded namespace like the merged ledger.
///
/// `git rev-parse --verify --quiet` exits `1` silently for "no such ref" —
/// the same exit-code convention [`has_commit`] relies on for `git cat-file
/// -e` — so that is reported as a clean `Ok(false)`, not an error. It also
/// exits `1` for a ref it cannot read, but warns on stderr; that, and any
/// other exit (bad repo config, an unreadable repo, a killed subprocess), is
/// `Err`, because "we could not tell" must stay distinguishable from "it is
/// gone".
pub(super) fn ref_exists_at(dir: &Path, refname: &str) -> io::Result<bool> {
    let output = git_untraced()
        .args(["rev-parse", "--verify", "--quiet", refname])
        .current_dir(dir)
        .output()?;
    if output.status.success() {
        return Ok(true);
    }
    // `--quiet` keeps a clean miss silent, so exit 1 with nothing on
    // stderr is "no such ref". Exit 1 *with* stderr is git skipping a ref
    // it could not read ("ignoring broken ref"): the ref may well exist, so
    // that is an error, not a miss.
    if output.status.code() == Some(1) && output.stderr.iter().all(u8::is_ascii_whitespace) {
        return Ok(false);
    }
    Err(io::Error::other(format!(
        "git rev-parse --verify {refname} in {dir:?} failed: status={:?} stderr={}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )))
}

/// Read a NUL-delimited snapshot so Git emits unquoted paths.
pub(super) fn status(dir: &Path) -> io::Result<Status> {
    let output = git_command()
        .args(["status", "--porcelain=v1", "-z"])
        .current_dir(dir)
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git status in {} failed: {}",
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    Ok(parse_status_porcelain(&output.stdout))
}

/// Parse `git status --porcelain=v1 -z` into the buckets on [`Status`].
pub(super) fn parse_status_porcelain(stdout: &[u8]) -> Status {
    use std::os::unix::ffi::OsStrExt;

    let mut out = Status::default();
    let mut fields = stdout.split(|&byte| byte == 0);
    while let Some(field) = fields.next() {
        let &[x, y, b' ', ref name @ ..] = field else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        // With -z, the destination comes first, followed by a separate source.
        if matches!(x, b'R' | b'C') || matches!(y, b'R' | b'C') {
            fields.next();
        }
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(name));
        // Untracked is exclusively `??` and never co-occurs with other
        // statuses — short-circuit so we don't double-bucket it as
        // staged-`?` or worktree-`?`.
        if x == b'?' && y == b'?' {
            out.untracked.push(path);
            continue;
        }
        // Index column: anything other than space (or `?`, handled
        // above) means the index differs from HEAD.
        if x != b' ' && x != b'?' {
            out.staged.push(path.clone());
        }
        // Worktree column: 'M' is modification, 'D' is deletion. Other
        // worktree codes (e.g. 'U' unmerged) don't fit the documented
        // buckets and are left to a future expansion.
        if y == b'M' {
            out.modified.push(path.clone());
        }
        if y == b'D' || x == b'D' {
            out.deleted.push(path);
        }
    }
    out
}

/// Check if a git working tree has uncommitted changes to tracked files.
/// Unlike `is_clean`, this ignores untracked files.
pub(super) fn has_uncommitted_changes(dir: &Path) -> io::Result<bool> {
    // -uno excludes untracked files from the output
    let output = git_command()
        .args(["status", "--porcelain", "-uno"])
        .current_dir(dir)
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(io::Error::other(format!("git status failed: {}", stderr)));
    }
    Ok(!output.stdout.is_empty())
}
