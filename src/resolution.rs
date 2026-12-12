//! Choose a commit by lookup policy and upstream binding. Preserve the
//! distinction between a failed lookup and a confirmed missing ref.

use std::io;
use std::path::Path;

use tracing::{debug, info, warn};

use crate::{
    fetch_sha_into, git_command, git_output, git_untraced, has_commit, quarantined_fetch,
    run_git_logged, stderr_excerpt, CloneError,
};

/// `git ls-remote <upstream_url> refs/heads/<branch>` — read upstream's
/// current SHA for `branch`. Returns `None` when the branch does not
/// exist upstream (ls-remote succeeds with empty stdout).
pub(super) fn ls_remote_branch(upstream_url: &str, branch: &str) -> io::Result<Option<String>> {
    let refname = format!("refs/heads/{branch}");
    let output = run_git_logged(
        git_command().args(["ls-remote", upstream_url, &refname]),
        "ls_remote",
        None,
    )?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "git ls-remote {upstream_url} {refname} failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let first_line = stdout.lines().next().unwrap_or("").trim();
    if first_line.is_empty() {
        return Ok(None);
    }
    // ls-remote line: "<sha>\t<refname>"
    let sha = first_line
        .split('\t')
        .next()
        .ok_or_else(|| io::Error::other("malformed ls-remote output"))?;
    Ok(Some(sha.to_string()))
}

/// The branch `upstream_url`'s `HEAD` names — its default branch — read
/// with `git ls-remote --symref`. A source whose `HEAD` names no branch (an
/// empty repository, say) is `UnresolvableRef`: no retry can conjure a
/// default branch, and the fix is for the caller to name one.
pub(super) fn default_branch(upstream_url: &str) -> Result<String, CloneError> {
    let output = run_git_logged(
        git_command().args(["ls-remote", "--symref", upstream_url, "HEAD"]),
        "ls_remote",
        None,
    )?;
    if !output.status.success() {
        return Err(CloneError::Other(io::Error::other(format!(
            "git ls-remote --symref {upstream_url} HEAD failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ))));
    }
    // The symref line for HEAD itself: "ref: refs/heads/<branch>\tHEAD".
    // `ls-remote` tail-matches the pattern, so other `*/HEAD` symrefs (a
    // branch *named* HEAD, say) can be listed too; only `HEAD`'s counts.
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| {
            let (target, name) = line.split_once('\t')?;
            (name == "HEAD")
                .then_some(target)?
                .strip_prefix("ref: refs/heads/")
        })
        .filter(|b| !b.is_empty())
        .map(str::to_string)
        .ok_or_else(|| CloneError::UnresolvableRef {
            refspec: "HEAD".to_string(),
            details: format!(
                "{upstream_url} names no default branch (its HEAD points at no branch, \
                 as in an empty repository). Name the branch to build the pool for."
            ),
        })
}

/// Resolve a ref (branch name, tag, `HEAD`, full or abbreviated SHA,
/// etc.) to a commit SHA in `dir`.
///
/// **Resolution order:**
/// 1. Local `git rev-parse --verify <refspec>^{commit}` — succeeds for full
///    SHAs, branches and tags already present in the repo, and `HEAD`. This
///    path works even when no `origin` remote is configured (local-only repos).
/// 2. If local resolution fails, origin is asked what `refspec` names
///    ([`ls_remote_lookup`]: a branch first, then a tag or other advertised
///    ref, annotated tags peeled to their commit), and exactly that oid is
///    fetched and returned. The oid travels in the call itself, never through
///    the repo-wide `FETCH_HEAD`, so a concurrent fetch into the same repo
///    cannot swap another caller's answer in.
/// 3. Still unresolved: the objects are swept in from every branch and tag
///    origin advertises ([`deepen_template_from_origin_refs`]) and local
///    rev-parse is retried once more. This is the step that resolves an
///    **abbreviated** commit id, which is a prefix git can only match against
///    a local object store and can never be sent over the wire.
/// 4. If everything fails, returns a terminal [`CloneError::UnresolvableRef`]
///    naming the ref, listing what was tried, and stating what to supply
///    instead.
///
/// **Staleness note:** for repos with an origin, local refs may be behind the
/// upstream tip — in the mirror, a branch label is set when the branch first
/// lands and never advanced. Where upstream's current tip is needed,
/// [`crate::ensure_branch`] answers it from origin directly rather than through this
/// function.
///
/// Failure modes:
/// - Ref doesn't exist locally *and* origin isn't configured (local-only repo)
///   → terminal `UnresolvableRef` mentioning every attempt.
/// - Ref doesn't exist locally *and* origin, asked, has no such ref or commit
///   → terminal `UnresolvableRef` mentioning every attempt.
/// - Origin configured but unreachable, or the repo unreadable (a malformed
///   config, say) → a retryable `CloneError::Other`: nothing established that
///   the name is absent.
pub(super) fn resolve_commit(dir: &Path, refspec: &str) -> Result<String, CloneError> {
    // Step 1: try local resolution first.  Works for full SHAs, local branches,
    // tags, HEAD, and any ref already cached locally.  Does not require a
    // network round-trip or an origin remote.
    let local_revparse = git_output(
        dir,
        &["rev-parse", "--verify", &format!("{refspec}^{{commit}}")],
    );
    if let Ok(sha) = local_revparse {
        return Ok(sha);
    }

    // Step 2: ask origin what `refspec` names — a branch, then a tag or
    // other advertised ref (see [`ls_remote_lookup`]) — and fetch exactly
    // that oid. The answer is the oid origin reported, carried in this call
    // rather than read back from `FETCH_HEAD`, which every fetch into this
    // repo overwrites. An origin that is configured but cannot be asked is
    // an error, not a miss: nothing here proves the name absent.
    // Operational failures below say what could not be resolved and that
    // retrying may succeed, rather than passing git's stderr through bare.
    let could_not_ask = |e: io::Error| {
        CloneError::Other(io::Error::new(
            e.kind(),
            format!(
                "cannot resolve {refspec:?} in {}: origin could not be asked, so the \
                 name's absence is not established (retryable): {e}",
                dir.display()
            ),
        ))
    };
    let mut tried = vec!["canonicalized against the local object store (no match)".to_string()];
    match ls_remote_lookup(dir, refspec, Source::Origin).map_err(could_not_ask)? {
        Some(oid) => {
            if !has_commit(dir, &oid)? {
                fetch_sha_into(dir, "origin", &oid).map_err(could_not_ask)?;
            }
            return canonicalize_commit(dir, &oid).map_err(CloneError::from);
        }
        None => tried.push(format!(
            "asked origin for a branch or tag named {refspec:?} (none, or no origin \
             remote is configured)"
        )),
    }

    // A full object id can go on a `want` line, so ask origin for it
    // directly: that reaches a commit origin serves only through a ref
    // outside its branches and tags (a pull-request head, say), which the
    // sweep below cannot. A refusal (servers need not allow fetching by id)
    // or any other failure falls through to the sweep, which decides.
    if is_full_object_id(refspec) {
        match fetch_sha_into(dir, "origin", refspec) {
            Ok(()) => {
                if let Some(sha) =
                    probe_commit(dir, refspec).map_err(|e| could_not_confirm(refspec, e))?
                {
                    return Ok(sha);
                }
                tried.push(format!(
                    "fetched {refspec} from origin by id (no commit landed)"
                ));
            }
            Err(e) => tried.push(format!(
                "fetched {refspec} from origin by id (failed: {})",
                stderr_summary(&e.to_string())
            )),
        }
    }

    // Step 3: sweep origin's branches and tags into the local object store
    // and canonicalize once more. An abbreviated commit id lands here every
    // time: step 2 asked origin for a *ref* by that name, which an
    // abbreviation never is, so its miss says nothing about whether the
    // commit exists. With the objects local, `rev-parse` can match the
    // prefix.
    match deepen_template_from_origin_refs(dir, Source::Origin).map_err(could_not_ask)? {
        0 => tried.push(
            "swept origin's branches and tags (origin advertises none, or no origin \
             remote is configured)"
                .to_string(),
        ),
        n => {
            if let Some(sha) =
                probe_commit(dir, refspec).map_err(|e| could_not_confirm(refspec, e))?
            {
                return Ok(sha);
            }
            tried.push(format!(
                "fetched the history behind all {n} branches and tags origin \
                 advertises, then re-canonicalized (still no match)"
            ));
        }
    }

    // Everything failed. The diagnostic names the ref, the repo, every step
    // that was tried, and the correction to make.
    Err(unresolvable(dir, refspec, &tried))
}

/// Resolve `input` (refname or sha) to a definite sha against `origin`,
/// guaranteeing the resolved sha's objects are reachable in `template`'s
/// object database.
///
/// # Race-free without locking
///
/// Every step is either a pure read ([`ls_remote_lookup`], [`has_commit`])
/// or writes only to git's per-object atomic object database
/// (`git fetch --no-write-fetch-head origin <sha>`). The resolver
/// **never reads or writes `FETCH_HEAD`** and **never touches
/// `refs/heads/*`** in any way that could race a concurrent allocator's
/// own Phase 2 fetch. That is what lets Phase 2 run with no lock held.
///
/// # Decision tree
///
/// 1. Ask origin whether `input` is an advertised refname
///    ([`ls_remote_lookup`], which writes nothing locally). If it is,
///    origin reports the authoritative sha for that name. Then ensure
///    the template has that sha — if not, sha-direct fetch from origin
///    lands it. Returns the resolved sha.
/// 2. Otherwise treat `input` as a commit-ish and canonicalize it
///    against the template's own object store
///    (`rev-parse --verify <input>^{commit}`). This is what resolves a
///    full or abbreviated sha whose objects the template already holds.
/// 3. Still unresolved: the template's object store is missing the
///    commit, so deepen it from origin and retry step 2.
///    - **Full object id** → sha-direct fetch of exactly that id. The
///      wire protocol names one complete object id per `want` line, so
///      this is the only input shape a sha-direct fetch can carry, and
///      it works only where the server opts in
///      (`uploadpack.allowAnySHA1InWant` / `allowReachableSHA1InWant`,
///      neither of them a git default) or over the always-permissive
///      local transport.
///    - **Any other input, including an abbreviated sha** →
///      [`deepen_template_from_origin_refs`], which lands the objects
///      behind every branch and tag origin advertises. An abbreviation
///      is a prefix, matched by git against a local object store; it can
///      never be sent over the wire, so the only way to resolve one is
///      to have the objects locally first. A full id that the server
///      refuses to serve directly also lands here, since a commit
///      reachable from a ref arrives with that ref's history.
///
/// Anything that survives all three steps resolves nowhere, and is
/// reported as a terminal [`CloneError::UnresolvableRef`] naming the
/// input, listing what was tried, and saying what to supply instead.
///
/// # Refname vs sha precedence
///
/// `git ls-remote <url> <pattern>` matches against advertised refs.
/// 40-hex shas are *not* advertised, so a sha input falls through to
/// step 2 cleanly. If a caller passes an ambiguous string that happens
/// to match a refname *and* is structurally a sha, the refname wins
/// (step 1 returns first) — this is the expected behavior for
/// commit-addressed APIs that occasionally see branch names.
fn resolve_input_to_sha(template: &Path, input: &str) -> Result<String, CloneError> {
    info!(target: "clone_pool::resolve", input = %input, "resolve_input_to_sha entry");
    let start = std::time::Instant::now();

    // Step 1: ls-remote against origin. Read-only; writes nothing
    // locally. `Ok(None)` means "no advertised ref matched"; we fall
    // through and treat `input` as a sha. `Err` propagates so genuine
    // ls-remote failures (network down, transport error) aren't
    // silently swallowed.
    if let Some(sha) = ls_remote_lookup(template, input, Source::Origin)? {
        debug!(
            target: "clone_pool::resolve",
            input = %input,
            sha = %sha,
            "ls-remote hit; input is an advertised refname"
        );
        // Refname resolved at origin. Ensure objects are present in
        // template ODB. A sha-direct fetch is the only way to land
        // objects without touching refs/heads/* (which would race a
        // concurrent allocator running on a different branch) or
        // writing FETCH_HEAD (which would race a concurrent allocator
        // resolving a different input at the same time).
        if !has_commit(template, &sha)? {
            debug!(
                target: "clone_pool::resolve",
                input = %input,
                sha = %sha,
                "template ODB lacks sha; fetching by sha (--no-write-fetch-head)"
            );
            if let Err(e) = fetch_sha_into(template, "origin", &sha) {
                warn!(
                    target: "clone_pool::resolve",
                    input = %input,
                    sha = %sha,
                    error = %e,
                    elapsed_ms = start.elapsed().as_millis() as u64,
                    "sha-direct fetch for ls-remote-resolved refname failed"
                );
                return Err(e.into());
            }
        } else {
            debug!(
                target: "clone_pool::resolve",
                input = %input,
                sha = %sha,
                "template ODB already has sha; no fetch needed"
            );
        }
        info!(
            target: "clone_pool::resolve",
            input = %input,
            sha = %sha,
            resolution_path = "ls_remote_hit",
            elapsed_ms = start.elapsed().as_millis() as u64,
            "resolve_input_to_sha: resolved"
        );
        return Ok(sha);
    }

    // Step 2: not advertised by origin. Canonicalize `input` against
    // the template's own ODB. `rev-parse --verify <input>^{commit}`
    // accepts shas (full or abbreviated), local refnames cached in the
    // template (e.g. `refs/heads/feat/x` left behind by an older
    // bootstrap), `HEAD~N`, and so on — and crucially returns the
    // resolved *commit sha*, never the input string. Returning the
    // input string would break `reset_to(dest, refname)` because the
    // dest clone (cloned from the local template) does not carry
    // `refs/heads/*` from the source.
    if let Ok(sha) = canonicalize_commit(template, input) {
        debug!(
            target: "clone_pool::resolve",
            input = %input,
            sha = %sha,
            "resolve_input_to_sha: canonicalized locally without fetch"
        );
        info!(
            target: "clone_pool::resolve",
            input = %input,
            sha = %sha,
            resolution_path = "local",
            elapsed_ms = start.elapsed().as_millis() as u64,
            "resolve_input_to_sha: resolved"
        );
        return Ok(sha);
    }

    // Step 3: the commit is not in the template's object store, so
    // deepen the store from origin and retry step 2. `tried` accumulates
    // one human-readable clause per attempt; if every attempt misses it
    // becomes the body of the terminal error, so whoever reads the
    // failure knows what was already ruled out.
    let mut tried = vec![
        "asked origin for an advertised ref of that name (no match)".to_string(),
        "canonicalized against the template's object store (commit absent)".to_string(),
    ];

    // A sha-direct fetch names one COMPLETE object id per `want` line, so
    // it is attempted only for a full object id. Sending an abbreviation
    // is not a slower way to get the same answer, it is a guaranteed
    // `fatal: couldn't find remote ref <abbrev>` — a message that reads
    // like a missing commit whether or not the commit exists, which is
    // exactly how a live commit copied out of a document in short form
    // gets reported as unresolvable.
    if is_full_object_id(input) {
        debug!(
            target: "clone_pool::resolve",
            input = %input,
            "input is a full object id; fetching it directly (--no-write-fetch-head)"
        );
        match fetch_sha_into(template, "origin", input) {
            Ok(()) => {
                if let Some(sha) =
                    probe_commit(template, input).map_err(|e| could_not_confirm(input, e))?
                {
                    info!(
                        target: "clone_pool::resolve",
                        input = %input,
                        sha = %sha,
                        resolution_path = "sha_direct_fetch",
                        elapsed_ms = start.elapsed().as_millis() as u64,
                        "resolve_input_to_sha: resolved"
                    );
                    return Ok(sha);
                }
                tried.push(
                    "fetched that object id directly from origin (fetch reported \
                     success but the commit is still absent)"
                        .to_string(),
                );
            }
            Err(e) => {
                // Not fatal on its own: a server that has not opted into
                // serving arbitrary object ids refuses every such request,
                // including for commits it happily serves via a ref. The
                // ref sweep below is the answer for those.
                debug!(
                    target: "clone_pool::resolve",
                    input = %input,
                    error = %e,
                    "sha-direct fetch refused; falling through to the ref sweep"
                );
                tried.push(format!(
                    "fetched that object id directly from origin (refused: {})",
                    stderr_summary(&e.to_string())
                ));
            }
        }
    }

    // Land every object behind every branch and tag origin advertises,
    // then retry the canonicalization. This is what resolves an
    // abbreviated sha: an abbreviation is a prefix matched against a
    // local object store, so the objects have to be here first.
    let swept = match deepen_template_from_origin_refs(template, Source::Origin) {
        Ok(0) => {
            tried.push(
                "swept origin's branches and tags (origin advertises none, or the \
                 template has no origin remote)"
                    .to_string(),
            );
            0
        }
        Ok(n) => {
            if let Some(sha) =
                probe_commit(template, input).map_err(|e| could_not_confirm(input, e))?
            {
                info!(
                    target: "clone_pool::resolve",
                    input = %input,
                    sha = %sha,
                    refs_swept = n,
                    resolution_path = "origin_ref_sweep",
                    elapsed_ms = start.elapsed().as_millis() as u64,
                    "resolve_input_to_sha: resolved"
                );
                return Ok(sha);
            }
            tried.push(format!(
                "fetched the history behind all {n} branches and tags origin \
                 advertises, then re-canonicalized (still no match)"
            ));
            n
        }
        Err(e) => {
            warn!(
                target: "clone_pool::resolve",
                input = %input,
                error = %e,
                "origin ref sweep failed"
            );
            // A sweep that failed established nothing about whether the
            // commit exists, so this is retryable, not `UnresolvableRef`.
            return Err(CloneError::Other(io::Error::new(
                e.kind(),
                format!(
                    "cannot resolve {input:?}: sweeping origin's branches and tags failed, \
                     so its absence is not established (retryable): {e}"
                ),
            )));
        }
    };

    warn!(
        target: "clone_pool::resolve",
        input = %input,
        refs_swept = swept,
        elapsed_ms = start.elapsed().as_millis() as u64,
        "resolve_input_to_sha: input resolves nowhere"
    );
    Err(unresolvable(template, input, &tried))
}

/// The retryable error for a probe that failed after origin's objects
/// landed: nothing established that `input` is absent.
fn could_not_confirm(input: &str, e: io::Error) -> CloneError {
    CloneError::Other(io::Error::new(
        e.kind(),
        format!(
            "cannot resolve {input:?}: probing for it after landing origin's objects \
             failed, so its absence is not established (retryable): {e}"
        ),
    ))
}

/// Build the terminal [`CloneError::UnresolvableRef`] for an input that
/// resolved nowhere.
///
/// The message is written for whoever has to act on it — often a program
/// or an agent reading a failure reason with no human in the loop. It
/// therefore names the offending input, lists what was already tried so a
/// retry of the same thing is visibly pointless,
/// and ends with the concrete correction: supply a branch, a tag, or a
/// complete object id. Abbreviations get one extra sentence, because
/// theirs is the one case where the input can be *almost* right — a
/// prefix that is too short to be unique, or one of a commit that is on
/// no branch or tag at origin (unpushed, or only ever in a local clone).
pub(super) fn unresolvable(template: &Path, input: &str, tried: &[String]) -> CloneError {
    let mut details = format!(
        "cannot resolve {input:?} in {}: {}.",
        template.display(),
        tried.join("; "),
    );
    if is_abbreviated_object_id(input) {
        details.push_str(
            " An abbreviated commit id resolves only against commits origin \
             actually publishes: check that it is long enough to be unique and \
             that the commit has been pushed to a branch or tag.",
        );
    }
    details.push_str(" Supply a branch name, a tag, or a full commit SHA that exists on origin.");
    CloneError::UnresolvableRef {
        refspec: input.to_string(),
        details,
    }
}

/// `git rev-parse --verify <input>^{commit}` in `dir` — resolve any
/// commit-ish git can match against `dir`'s object store (a full or
/// abbreviated sha, a local refname, `HEAD~2`, …) to the full sha of the
/// **commit** it names, dereferencing annotated tags on the way.
///
/// Always returns the resolved sha, never the input string: a caller that
/// echoed the input back would hand a refname to `reset_to` in a clone
/// that does not carry the template's `refs/heads/*`.
pub(super) fn canonicalize_commit(dir: &Path, input: &str) -> io::Result<String> {
    git_output(
        dir,
        &["rev-parse", "--verify", &format!("{input}^{{commit}}")],
    )
}

/// Resolve `input` to a commit in `dir`, telling a miss from a failed read:
/// `Ok(Some(sha))` found, `Ok(None)` no single commit matches (git exits 1
/// and, under `--quiet`, says nothing — true of an unknown name and of an
/// ambiguous abbreviation alike), and `Err` for anything else, since a probe
/// that could not run establishes nothing about whether the commit exists.
fn probe_commit(dir: &Path, input: &str) -> io::Result<Option<String>> {
    let out = git_untraced()
        .args([
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{input}^{{commit}}"),
        ])
        .current_dir(dir)
        .output()?;
    if out.status.success() {
        return Ok(Some(
            String::from_utf8_lossy(&out.stdout).trim().to_string(),
        ));
    }
    if out.status.code() == Some(1) && out.stderr.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    Err(io::Error::other(format!(
        "git rev-parse --verify {input} in {dir:?} failed: status={:?} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stderr).trim()
    )))
}

/// Whether `input` is a complete git object id: 40 hex characters under
/// SHA-1, 64 under SHA-256. Only this shape can ride a `want` line to a
/// server, so only this shape is worth a sha-direct fetch.
fn is_full_object_id(input: &str) -> bool {
    matches!(input.len(), 40 | 64) && input.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether `input` looks like an *abbreviation* of an object id: hex, and
/// long enough for git to accept as a prefix (4 characters), but shorter
/// than a complete id. A hex string this short can equally be a legal
/// branch name (`cafe`, `dead`, `1234abc`) — nothing rejects one — so this
/// is a shape heuristic only, never sufficient on its own to conclude
/// `input` is a sha. An upstream ref can claim the same name.
fn is_abbreviated_object_id(input: &str) -> bool {
    (4..40).contains(&input.len()) && input.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Resolve `input` for a handle bound to `upstream` ([`crate::RepoPool::with_upstream`])
/// and make sure `dir`'s object store holds the commit.
///
/// A name — branch, tag, `HEAD`, any advertised ref — is asked of `upstream`
/// only, on every call: a label in `dir`, or another source's ref, never
/// answers for a bound handle. An object id (full or abbreviated) is matched
/// against objects only, never against a ref whose name happens to look like
/// hex ([`commit_by_object_id`]); objects are immutable, so one already in the
/// store, whichever source brought it, is the commit the id names. A missing
/// commit is fetched by id from `upstream`, and an abbreviation by sweeping
/// the history behind `upstream`'s branches and tags. Every fetch goes through
/// the quarantine ([`quarantined_fetch`]), so the store's completeness holds
/// for bound sources too, and none writes a ref or `FETCH_HEAD`.
///
/// An `upstream` that cannot be asked is a retryable error, never a miss.
pub(super) fn resolve_bound(dir: &Path, input: &str, upstream: &str) -> Result<String, CloneError> {
    let source = Source::Url(upstream);
    let could_not_ask = |e: io::Error| {
        CloneError::Other(io::Error::new(
            e.kind(),
            format!(
                "cannot resolve {input:?} against {upstream}: the source could not be \
                 asked, so the name's absence is not established (retryable): {e}"
            ),
        ))
    };
    if let Some(oid) = ls_remote_lookup(dir, input, source).map_err(could_not_ask)? {
        if !has_commit(dir, &oid)? {
            fetch_sha_into(dir, upstream, &oid).map_err(could_not_ask)?;
        }
        return canonicalize_commit(dir, &oid).map_err(CloneError::from);
    }
    if is_full_object_id(input) || is_abbreviated_object_id(input) {
        if let Some(sha) = commit_by_object_id(dir, input)? {
            return Ok(sha);
        }
        if is_full_object_id(input) && fetch_sha_into(dir, upstream, input).is_ok() {
            if let Some(sha) = commit_by_object_id(dir, input)? {
                return Ok(sha);
            }
        }
        deepen_template_from_origin_refs(dir, source).map_err(could_not_ask)?;
        if let Some(sha) = commit_by_object_id(dir, input)? {
            return Ok(sha);
        }
    }
    Err(CloneError::UnresolvableRef {
        refspec: input.to_owned(),
        details: format!(
            "{input:?} names no branch, tag or commit of {upstream}: asked it for an \
             advertised ref of that name, and looked for the commit by id. Supply a \
             branch or tag {upstream} advertises, or a commit id it serves."
        ),
    })
}

/// Whether `input` is the complete object id of a commit `dir` holds,
/// asked of the object store alone, so neither a prefix nor a ref named like
/// an id qualifies. Ids compare without regard to case, as git reads them.
pub(super) fn held_full_id(dir: &Path, input: &str) -> io::Result<bool> {
    Ok(is_full_object_id(input)
        && commit_by_object_id(dir, input)?.is_some_and(|sha| sha.eq_ignore_ascii_case(input)))
}

/// The commit `input` names as an object id (full or abbreviated), matched
/// against `dir`'s objects only. `rev-parse --verify` would also accept a ref
/// whose name looks like hex, so the id is first disambiguated in the object
/// store. `Ok(None)` when no object, or more than one, matches, or the match
/// is not a commit.
fn commit_by_object_id(dir: &Path, input: &str) -> io::Result<Option<String>> {
    let matches = git_output(dir, &["rev-parse", &format!("--disambiguate={input}")])?;
    let mut matches = matches.lines();
    let (Some(sha), None) = (matches.next(), matches.next()) else {
        return Ok(None);
    };
    Ok((git_output(dir, &["cat-file", "-t", sha])? == "commit").then(|| sha.to_owned()))
}

/// Pin the request in the mirror before consulting the destination. A held
/// full id (including retained work) needs no upstream access. A failed
/// speculative read leaves the decision to the normal source resolver.
/// Names and prefixes always go through that resolver exactly once.
pub(super) fn resolve_for_allocation(
    template: &Path,
    input: &str,
    upstream: Option<&str>,
) -> Result<String, CloneError> {
    match held_full_id(template, input) {
        Ok(true) => return Ok(input.to_ascii_lowercase()),
        Ok(false) => {}
        Err(e) => debug!(target: "clone_pool::materialize", %input, error = %e,
            "mirror probe failed, resolving against source"),
    }
    match upstream {
        Some(upstream) => resolve_bound(template, input, upstream),
        None => resolve_input_to_sha(template, input),
    }
}

/// Collapse a multi-line git error into one line for embedding in an
/// error message.
fn stderr_summary(text: &str) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() > 200 {
        one_line.chars().take(200).collect::<String>() + "…"
    } else {
        one_line
    }
}

/// Land the objects behind every branch and tag `origin` advertises into
/// `template`'s object store, creating **no ref and no `FETCH_HEAD`**.
/// Returns how many refs were swept; `Ok(0)` means origin advertised
/// nothing (or the template has no origin), and no fetch ran.
///
/// # Why a sweep at all
///
/// An abbreviated commit id is a *prefix*, and git matches prefixes only
/// against a local object store — there is no wire request for "the
/// commit starting with these characters". The same is true of a full id
/// whose server has not opted into `uploadpack.allowAnySHA1InWant`. In
/// both cases the only way to resolve the input is to have the objects
/// locally, and the objects for anything origin publishes arrive with the
/// history of the refs that reach it.
///
/// # Why it is invisible to concurrent allocators
///
/// Each listed tip is fetched by its object id — `origin <oid>`, with no
/// destination ref — through [`quarantined_fetch`], so git updates no local
/// ref, `--no-write-fetch-head` suppresses the one file such a fetch would
/// otherwise write, and the history walked is exactly the history fetched. That keeps the two invariants clone-pool's lock-free
/// Phase 2 rests on: `refs/heads/*` is never moved (a concurrent
/// allocator resolving a different branch would race it) and `FETCH_HEAD`
/// is never written (a concurrent resolve of a different input would race
/// that). Objects land unreferenced, which is the shape the rest of the
/// pool already expects — see [`crate::prepare_clone`], which sha-direct fetches
/// out of the template precisely because a resolved commit is routinely
/// in the template's object store and at none of its refs.
///
/// # Cost
///
/// This is the last resort in [`resolve_input_to_sha`], reached only
/// after a refname lookup and a local canonicalization have both missed.
/// It transfers whatever history of origin's branches and tags the
/// template lacks — bounded, but not small on a repository the template
/// was seeded shallowly from. `refs/heads/*` and `refs/tags/*` only:
/// hidden namespaces some hosts advertise (a forge's per-pull-request
/// refs, say) can outnumber the branches by orders of magnitude and hold
/// nothing a caller names.
fn deepen_template_from_origin_refs(template: &Path, source: Source) -> io::Result<usize> {
    let refs = ls_remote_all_refs(template, source)?;
    if refs.is_empty() {
        return Ok(0);
    }
    debug!(
        target: "clone_pool::resolve",
        refs = refs.len(),
        "deepen_template_from_origin_refs: sweeping origin's branches and tags"
    );
    // Chunked so a repository with a very large ref count cannot overflow
    // the argument list. Ordinary repositories sweep in a single fetch.
    //
    // Each chunk fetches the listed *shas*, not the ref names, and walks
    // exactly those: what lands is what was walked, even if a ref moves
    // after the listing. (A server may refuse a sha that stopped being a tip
    // in between; that fails the sweep, retryably.) Fetching by id also
    // writes no ref, so concurrent sweeps have nothing to contend over.
    for chunk in refs.chunks(256) {
        let tips: Vec<&str> = chunk.iter().map(|(sha, _)| sha.as_str()).collect();
        let mut args: Vec<&str> = vec!["--no-tags", "--no-write-fetch-head", source.arg()];
        args.extend_from_slice(&tips);
        quarantined_fetch(template, &args, &tips)?;
    }
    Ok(refs.len())
}

/// Every branch and tag `origin` advertises, as `(sha, refname)`, via
/// `git ls-remote --refs --heads --tags origin` (a pure read that writes
/// nothing locally). An unconfigured origin yields an empty list, matching
/// [`ls_remote_lookup`]'s no-origin handling: a template with no
/// upstream can still serve commits its own object store already holds.
/// An origin that is configured but cannot be asked is an error — an
/// empty list would read as "origin has nothing", which it has not said.
fn ls_remote_all_refs(template: &Path, source: Source) -> io::Result<Vec<(String, String)>> {
    if matches!(source, Source::Origin) && !origin_configured(template)? {
        return Ok(Vec::new());
    }
    let stdout = git_output(
        template,
        &["ls-remote", "--refs", "--heads", "--tags", source.arg()],
    )?;
    Ok(stdout.lines().filter_map(parse_ls_remote_line).collect())
}

/// Where a pool operation asks about names and fetches history from: the
/// mirror's own `origin`, or a source a handle is bound to
/// ([`crate::RepoPool::with_upstream`]). A bound source is passed to git as a URL
/// or path on the command line, so it never changes the mirror's
/// configuration or remote-tracking refs.
#[derive(Clone, Copy, Debug)]
enum Source<'a> {
    Origin,
    Url(&'a str),
}

impl<'a> Source<'a> {
    /// The argument git takes for this source: the remote name or the URL.
    fn arg(self) -> &'a str {
        match self {
            Source::Origin => "origin",
            Source::Url(url) => url,
        }
    }
}

/// `git ls-remote --exit-code origin <input>` — ask origin whether
/// `input` is an advertised refname, and if so return the sha origin
/// reports for it.
///
/// # Exit-code semantics
///
/// - 0 → at least one ref matched. Output is one or more
///   `<sha>\t<refname>\n` lines.
/// - 2 → no ref matched (when `--exit-code` is passed). We map this to
///   `Ok(None)` so callers can fall through to a sha-direct path.
/// - other non-zero → real error (transport, auth, malformed URL).
///   Surfaced as `Err`.
///
/// # No-origin handling
///
/// If the template has no `origin` remote configured (local-only test
/// fixtures, exotic setups), ls-remote fails with a recognizable error.
/// We treat that as "no advertised ref" (`Ok(None)`) so the resolver
/// can still serve commits that are already in the template ODB. A
/// refname input against a local-only template will fall through to
/// the sha-direct fetch in step 2 and fail with a clear error — which
/// is the right outcome (you can't resolve `master` against a repo
/// with no upstream to ask).
///
/// # Refname-vs-tag precedence
///
/// Only a ref named exactly by `input` counts: `refs/heads/<input>`, then
/// `refs/tags/<input>`, then `refs/<input>` (git's own rule, so a
/// forge-style `pull/1/head` names `refs/pull/1/head`), then `input` itself
/// when it is a fully-qualified refname or `HEAD`. A ref that merely ends in `input` — which
/// `ls-remote`'s tail matching also lists — is ignored, so `foo` never
/// resolves to `team/foo`. Branch before tag is the typical caller intent
/// for `target_branch`-style inputs: a branch named `v1.0` beats a tag
/// named `v1.0` when both exist.
///
/// # Annotated tag handling
///
/// `git ls-remote <url> <tag>` returns the *tag object* sha for
/// annotated tags. To land the commit the tag points at, we also
/// query `<input>^{}` which returns the dereferenced commit sha. When
/// both are reported, we prefer the dereferenced (`^{}`) sha because
/// that's the commit callers want to check out. Lightweight tags
/// report only the commit sha (no `^{}` entry), so the same logic
/// works uniformly.
fn ls_remote_lookup(template: &Path, input: &str, source: Source) -> io::Result<Option<String>> {
    // `ls-remote`'s patterns match the *tail* of a refname, so `foo` also
    // lists `refs/heads/team/foo` and `refs/pull/1/foo`. Ask once for
    // `<input>` and `<input>^{}` (the peeled line of an annotated tag), then
    // keep only a line whose name is exactly one this input can name.
    let deref_pattern = format!("{input}^{{}}");
    let (status, stdout) = run_ls_remote(template, &[input, &deref_pattern], source)?;
    if !matches!(status, LsRemoteStatus::Match) {
        return Ok(None);
    }
    let advertised: Vec<(String, String)> =
        stdout.lines().filter_map(parse_ls_remote_line).collect();
    let mut candidates = vec![
        format!("refs/heads/{input}"),
        format!("refs/tags/{input}^{{}}"),
        format!("refs/tags/{input}"),
        // Git's own `refs/<name>` rule: `pull/1/head` is `refs/pull/1/head`.
        format!("refs/{input}^{{}}"),
        format!("refs/{input}"),
    ];
    if input.starts_with("refs/") || input == "HEAD" {
        candidates.push(deref_pattern.clone());
        candidates.push(input.to_string());
    }
    Ok(candidates.iter().find_map(|name| {
        advertised
            .iter()
            .find(|(_, refname)| refname == name)
            .map(|(sha, _)| sha.clone())
    }))
}

/// Whether `dir` has an `origin` remote, by `git config --get
/// remote.origin.url`'s exit code — git's stable API for the question:
/// 0 is set, 1 is unset. Any other outcome (a malformed config file, say)
/// is an error, never "unset": reading it as "no origin" would let a
/// resolver report a name as terminally unresolvable on the strength of a
/// repository it could not even read.
fn origin_configured(dir: &Path) -> io::Result<bool> {
    let out = git_command()
        .args(["config", "--get", "remote.origin.url"])
        .current_dir(dir)
        .output()?;
    match out.status.code() {
        Some(0) => Ok(true),
        Some(1) => Ok(false),
        _ => Err(io::Error::other(format!(
            "git config --get remote.origin.url in {dir:?} failed: status={:?} stderr={}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))),
    }
}

/// Result of an `ls-remote --exit-code` invocation.
enum LsRemoteStatus {
    /// Exit 0: at least one ref matched.
    Match,
    /// Exit 2: no refs matched (with `--exit-code`).
    NoMatch,
    /// ls-remote failed with no-origin-configured (typical of
    /// local-only repos). Treated as `NoMatch` by callers.
    NoOrigin,
}

/// Invoke `git ls-remote --exit-code origin <patterns...>` against the
/// template. Returns the classified status plus stdout (only meaningful
/// for `Match`). Errors that aren't no-match / no-origin propagate as
/// `Err`.
///
/// # No-origin detection
///
/// Before invoking ls-remote we probe `git config --get
/// remote.origin.url` ([`origin_configured`]). Exit 0 = origin
/// configured, 1 = unset, anything else = an error (a malformed config,
/// say), never read as "unset".
/// `git config`'s exit code is git's stable API for this — locale-
/// independent and version-independent — so we never have to parse
/// ls-remote's stderr to classify the "no origin" case. The
/// post-ls-remote dispatch is then purely exit-code based:
/// 0 → `Match`, 2 → `NoMatch`, anything else → `Err`.
fn run_ls_remote(
    template: &Path,
    patterns: &[&str],
    source: Source,
) -> io::Result<(LsRemoteStatus, String)> {
    // Probe origin config first. Exit code is git's API for this query;
    // no stderr inspection. If origin is not configured (local-only
    // templates, exotic setups), short-circuit to `NoOrigin` so the
    // resolver can still serve commits already present in the template
    // ODB.
    // A bound source is always configured: it is the URL itself.
    if matches!(source, Source::Origin) && !origin_configured(template)? {
        return Ok((LsRemoteStatus::NoOrigin, String::new()));
    }

    let mut args: Vec<&str> = vec!["ls-remote", "--exit-code", source.arg()];
    args.extend_from_slice(patterns);
    let start = std::time::Instant::now();
    let output = git_command().args(&args).current_dir(template).output()?;
    let elapsed_ms = start.elapsed().as_millis() as u64;
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    match output.status.code() {
        // Exit 0 (match) and 2 (--exit-code: no match) are both expected
        // outcomes of the probe, not failures.
        Some(code @ (0 | 2)) => {
            debug!(
                target: "clone_pool::git",
                operation = "ls_remote",
                exit_code = code,
                elapsed_ms,
                dir = %template.display(),
                "git subprocess completed"
            );
            if code == 0 {
                Ok((LsRemoteStatus::Match, stdout))
            } else {
                Ok((LsRemoteStatus::NoMatch, stdout))
            }
        }
        Some(_) => {
            // Origin is configured (we probed above) but the command
            // failed for another reason — transport error, auth, bad
            // URL, etc. Surface as a real error; do not classify by
            // stderr substrings.
            let stderr = String::from_utf8_lossy(&output.stderr);
            warn!(
                target: "clone_pool::git",
                operation = "ls_remote",
                exit_code = output.status.code().unwrap_or(-1),
                elapsed_ms,
                dir = %template.display(),
                stderr = %stderr_excerpt(&output.stderr),
                "git subprocess exited non-zero"
            );
            Err(io::Error::other(format!(
                "git ls-remote --exit-code {} {patterns:?} in {} failed: {}",
                source.arg(),
                template.display(),
                stderr.trim()
            )))
        }
        None => Err(io::Error::other(format!(
            "git ls-remote --exit-code {} {patterns:?} in {} terminated by signal",
            source.arg(),
            template.display()
        ))),
    }
}

/// Parse one `<sha>\t<refname>` line. Returns `None` for blank /
/// malformed lines.
fn parse_ls_remote_line(line: &str) -> Option<(String, String)> {
    let mut parts = line.splitn(2, '\t');
    let sha = parts.next()?.trim();
    let refname = parts.next()?.trim();
    if sha.is_empty() || refname.is_empty() {
        return None;
    }
    Some((sha.to_string(), refname.to_string()))
}
