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
    child
        .stdin
        .as_mut()
        .expect("piped")
        .write_all(stdin.as_bytes())?;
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
/// at a different value; the caller re-reads the winner rather than
/// overwriting. `Err` when the transaction fails for any other reason
/// (lock contention, a malformed value, ...) — there is no winning value
/// to re-read, so this is never reported as a conflict.
///
/// Nothing outside this module's own tests calls it yet — a genuine
/// create-time conflict (a competing writer racing to name the *same*
/// ref at a *different* value) shows up once a caller needs compare-and-
/// swap creation rather than [`set_ref`]'s unconditional write.
#[allow(dead_code)]
pub(crate) fn create_ref(dir: &Path, refname: &str, sha: &str) -> io::Result<bool> {
    // Zero old-value means "must not exist"; git rejects the transaction
    // if it does, which is the compare-and-swap.
    let zero = "0".repeat(40);
    let stdin = format!("update {refname}\0{sha}\0{zero}\0");
    match run_txn(dir, stdin)? {
        Ok(()) => Ok(true),
        Err(stderr) => {
            let out = Command::new("git")
                .args([
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    &format!("{refname}^{{}}"),
                ])
                .current_dir(dir)
                .output()?;
            if !out.status.success() {
                // The ref does not exist, so the transaction did not fail
                // because of a value conflict — there is nothing to
                // re-read, so surface the real failure instead of
                // reporting a conflict that never happened.
                return Err(io::Error::other(format!(
                    "create {refname} -> {sha} failed: {stderr}"
                )));
            }
            // The ref exists: held at our value is success, anything else
            // is a genuine conflict.
            let current = String::from_utf8_lossy(&out.stdout).trim().to_string();
            Ok(current == sha)
        }
    }
}

/// Point `refname` at `sha` regardless of its current value.
pub(crate) fn set_ref(dir: &Path, refname: &str, sha: &str) -> io::Result<()> {
    let stdin = format!("update {refname}\0{sha}\0\0");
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
        stdin.push_str(&format!("delete {r}\0\0"));
    }
    match run_txn(dir, stdin)? {
        Ok(()) => Ok(()),
        Err(stderr) => Err(io::Error::other(format!(
            "deleting {} ref(s) failed, none were removed: {stderr}",
            refnames.len()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn bare(dir: &std::path::Path) -> std::path::PathBuf {
        let repo = dir.join("r.git");
        Command::new("git")
            .args(["init", "-q", "--bare"])
            .arg(&repo)
            .output()
            .unwrap();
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
        assert!(
            create_ref(&repo, "refs/t/x", &a).unwrap(),
            "same value is a no-op"
        );
        assert!(
            !create_ref(&repo, "refs/t/x", &b).unwrap(),
            "conflicting value refused"
        );
    }

    #[test]
    fn create_ref_surfaces_a_transient_failure_rather_than_a_false_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = bare(tmp.path());
        let a = blob(&repo, "a");

        // Block the ref's lock before the ref exists at all: the create
        // transaction fails, but there is no winning value to read back,
        // so this must surface as an error rather than `Ok(false)` (which
        // would misreport a conflict that never happened).
        std::fs::create_dir_all(repo.join("refs/t")).unwrap();
        std::fs::write(repo.join("refs/t/y.lock"), b"").unwrap();
        let err = create_ref(&repo, "refs/t/y", &a).unwrap_err();
        assert!(
            format!("{err}").contains("refs/t/y"),
            "names the blocked ref: {err}"
        );

        std::fs::remove_file(repo.join("refs/t/y.lock")).unwrap();
        let out = Command::new("git")
            .args(["rev-parse", "--verify", "--quiet", "refs/t/y"])
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(!out.status.success(), "the blocked ref was never created");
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
        let err =
            delete_refs(&repo, &["refs/t/one".to_string(), "refs/t/two".to_string()]).unwrap_err();
        assert!(
            format!("{err}").contains("refs/t/two"),
            "names the blocked ref: {err}"
        );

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
