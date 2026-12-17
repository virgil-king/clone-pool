//! CLI for managing a clone pool.

use clap::{ArgGroup, Parser, Subcommand};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clone_pool::{list_ownership, Pool, PushOutcome, Reachable, RemotePushOutcome, RepoPool, Sha};

#[derive(Parser)]
#[command(
    name = "clone-pool",
    about = "Manage a pool of reusable git clones",
    version
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Initialize a repo's mirror in the pool from a source URL or local path.
    Add {
        /// Root of the pool directory.
        pool_dir: PathBuf,
        /// Name of the repo within the pool.
        name: String,
        /// Source URL or local path to clone from.
        url: String,
        /// Branch to initialize the pool for. Defaults to the source's default branch.
        #[arg(long)]
        branch: Option<String>,
    },

    /// Resolve a branch to upstream's current tip and land it in the mirror. Prints the SHA.
    Ensure {
        pool_dir: PathBuf,
        name: String,
        #[arg(long)]
        branch: String,
    },

    /// Allocate a clone at <dest>, checked out to --commit.
    Acquire {
        pool_dir: PathBuf,
        name: String,
        /// Destination path for the clone. Must not already exist; missing parents are created.
        dest: PathBuf,
        /// Commit SHA the clone should be checked out to.
        #[arg(long)]
        commit: String,
        /// Session id to record ownership under. Pairs with `release --session`.
        #[arg(long)]
        session: Option<String>,
    },

    /// Return a clone to the pool's recycled slots.
    Release {
        /// Path to the clone to release.
        clone_dir: PathBuf,
        pool_dir: PathBuf,
        name: String,
        /// Required for session clones. Must match the id passed to `acquire`.
        #[arg(long)]
        session: Option<String>,
    },

    /// Hard-reset and clean a clone. Throws away all uncommitted work.
    Discard {
        clone_dir: PathBuf,
        pool_dir: PathBuf,
        name: String,
    },

    /// Remove a clone and its allocation record, keeping nothing, so its path can be acquired
    /// again. For a clone that cannot be released: unfinished, broken, or already deleted.
    Abandon {
        /// Path to the clone to abandon. It may already be gone.
        clone_dir: PathBuf,
        pool_dir: PathBuf,
        name: String,
    },

    /// Check that a clone is clean and contains --commit. Exits 1 if problems found.
    Validate {
        clone_dir: PathBuf,
        pool_dir: PathBuf,
        name: String,
        #[arg(long)]
        commit: String,
    },

    /// Retain commits from a clone in the pool under a namespace, so they outlive the clone's
    /// release. Prints each retained SHA.
    Retain {
        clone_dir: PathBuf,
        pool_dir: PathBuf,
        name: String,
        /// Namespace to retain under, e.g. `lead/child`. `drop` releases it.
        #[arg(long)]
        namespace: String,
        /// Commit to retain, resolved in the clone (a SHA, `HEAD`, ...). Repeatable.
        /// Defaults to the clone's HEAD.
        #[arg(long = "commit", value_name = "REV")]
        commits: Vec<String>,
    },

    /// Bring commits from the pool's mirror into a clone without moving its HEAD. With --commit,
    /// prints each SHA staged; with --namespace, prints how many retained refs the clone then
    /// has under it.
    #[command(group(ArgGroup::new("what").required(true).args(["namespace", "commits"])))]
    Stage {
        clone_dir: PathBuf,
        pool_dir: PathBuf,
        name: String,
        /// Stage every commit retained under this namespace and the namespaces nested in it.
        #[arg(long)]
        namespace: Option<String>,
        /// Full SHA of a commit the pool's mirror has. Repeatable.
        #[arg(long = "commit", value_name = "SHA")]
        commits: Vec<String>,
    },

    /// Push a commit the pool's mirror has to an upstream branch, creating the branch if it does not
    /// exist and otherwise only fast-forwarding it, then record it in the pool's merge ledger.
    /// Prints the outcome: created, pushed, already-at-tip, not-fast-forward, lease-stale,
    /// ref-already-exists, target-branch-missing or other-git-error.
    Push {
        pool_dir: PathBuf,
        name: String,
        /// Full SHA of the commit to push. Retain it first.
        #[arg(long)]
        commit: String,
        /// Upstream branch to create or fast-forward.
        #[arg(long)]
        branch: String,
    },

    /// Drop every commit retained under a namespace and the namespaces nested in it.
    Drop {
        pool_dir: PathBuf,
        name: String,
        #[arg(long)]
        namespace: String,
    },

    /// Report whether the pool durably holds a commit: prints `held` (exit 0) or `not-held`
    /// (exit 1).
    Reachable {
        pool_dir: PathBuf,
        name: String,
        /// Full SHA of the commit.
        commit: String,
    },

    /// Show each repo's mirror HEAD and recycled slot count.
    Status { pool_dir: PathBuf },

    /// Remove recycled slots for a repo (or all repos if <name> omitted).
    Clean {
        pool_dir: PathBuf,
        name: Option<String>,
    },

    /// List outstanding clone-pool ownership records for a session.
    Sessions {
        session_id: String,
        #[arg(long)]
        json: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli.command) {
        Ok(()) => ExitCode::SUCCESS,
        Err(CliError::Operation(msg)) => {
            let _ = writeln!(io::stderr(), "error: {}", msg);
            ExitCode::from(1)
        }
    }
}

enum CliError {
    Operation(String),
}

impl From<io::Error> for CliError {
    fn from(e: io::Error) -> Self {
        CliError::Operation(e.to_string())
    }
}

impl From<clone_pool::CloneError> for CliError {
    fn from(e: clone_pool::CloneError) -> Self {
        CliError::Operation(e.to_string())
    }
}

fn run(cmd: Command) -> Result<(), CliError> {
    match cmd {
        Command::Add {
            pool_dir,
            name,
            url,
            branch,
        } => cmd_add(&pool_dir, &name, &url, branch.as_deref()),
        Command::Ensure {
            pool_dir,
            name,
            branch,
        } => cmd_ensure(&pool_dir, &name, &branch),
        Command::Acquire {
            pool_dir,
            name,
            dest,
            commit,
            session,
        } => cmd_acquire(&pool_dir, &name, &dest, &commit, session.as_deref()),
        Command::Release {
            clone_dir,
            pool_dir,
            name,
            session,
        } => cmd_release(&clone_dir, &pool_dir, &name, session.as_deref()),
        Command::Discard {
            clone_dir,
            pool_dir,
            name,
        } => cmd_discard(&clone_dir, &pool_dir, &name),
        Command::Abandon {
            clone_dir,
            pool_dir,
            name,
        } => cmd_abandon(&clone_dir, &pool_dir, &name),
        Command::Validate {
            clone_dir,
            pool_dir,
            name,
            commit,
        } => cmd_validate(&clone_dir, &pool_dir, &name, &commit),
        Command::Retain {
            clone_dir,
            pool_dir,
            name,
            namespace,
            commits,
        } => cmd_retain(&clone_dir, &pool_dir, &name, &namespace, &commits),
        Command::Stage {
            clone_dir,
            pool_dir,
            name,
            namespace,
            commits,
        } => cmd_stage(&clone_dir, &pool_dir, &name, namespace.as_deref(), &commits),
        Command::Push {
            pool_dir,
            name,
            commit,
            branch,
        } => cmd_push(&pool_dir, &name, &commit, &branch),
        Command::Drop {
            pool_dir,
            name,
            namespace,
        } => cmd_drop(&pool_dir, &name, &namespace),
        Command::Reachable {
            pool_dir,
            name,
            commit,
        } => cmd_reachable(&pool_dir, &name, &commit),
        Command::Status { pool_dir } => cmd_status(&pool_dir),
        Command::Clean { pool_dir, name } => cmd_clean(&pool_dir, name.as_deref()),
        Command::Sessions { session_id, json } => cmd_sessions(&session_id, json),
    }
}

fn state_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("CLONE_POOL_STATE_DIR") {
        return PathBuf::from(dir);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home).join(".clone-pool").join("sessions")
}

fn cmd_add(pool_dir: &Path, name: &str, url: &str, branch: Option<&str>) -> Result<(), CliError> {
    let repo = Pool::open(pool_dir).repo(name);
    if repo.is_initialized() {
        return Err(CliError::Operation(format!(
            "mirror already exists for {} in {}",
            name,
            pool_dir.display()
        )));
    }
    let sha = repo.init(url, branch)?;
    println!("{}", sha);
    Ok(())
}

fn cmd_ensure(pool_dir: &Path, name: &str, branch: &str) -> Result<(), CliError> {
    let repo = Pool::open(pool_dir).repo(name);
    if !repo.is_initialized() {
        return Err(CliError::Operation(format!(
            "mirror does not exist for {} in {} — use `add` first",
            name,
            pool_dir.display()
        )));
    }
    let sha = repo.ensure_branch(branch)?;
    println!("{}", sha);
    Ok(())
}

fn cmd_acquire(
    pool_dir: &Path,
    name: &str,
    dest: &Path,
    commit: &str,
    session: Option<&str>,
) -> Result<(), CliError> {
    let repo = Pool::open(pool_dir).repo(name);
    if !repo.is_initialized() {
        return Err(CliError::Operation(format!(
            "mirror does not exist for {} in {} — use `add` first",
            name,
            pool_dir.display()
        )));
    }
    if let Some(id) = session {
        repo.allocate_for_session(dest, commit, &state_dir(), id)?;
    } else {
        repo.allocate(dest, commit)?;
    }
    Ok(())
}

fn cmd_release(
    clone_dir: &Path,
    pool_dir: &Path,
    name: &str,
    session: Option<&str>,
) -> Result<(), CliError> {
    let clone = Pool::open(pool_dir).repo(name).adopt(clone_dir)?;
    match session {
        Some(id) => clone.release_for_session(id)?,
        None => clone.release()?,
    }
    Ok(())
}

/// No `--session`: a session's ownership record for the clone is pruned
/// once its directory is gone, which `discard` sees to.
fn cmd_abandon(clone_dir: &Path, pool_dir: &Path, name: &str) -> Result<(), CliError> {
    Pool::open(pool_dir).repo(name).discard(clone_dir)?;
    Ok(())
}

fn cmd_discard(clone_dir: &Path, pool_dir: &Path, name: &str) -> Result<(), CliError> {
    Pool::open(pool_dir)
        .repo(name)
        .adopt(clone_dir)?
        .discard_changes()?;
    Ok(())
}

fn cmd_validate(
    clone_dir: &Path,
    pool_dir: &Path,
    name: &str,
    commit: &str,
) -> Result<(), CliError> {
    // adopt validates path existence + git-repo-ness + matching allocation
    // record; report any of those as the surfaced problem rather than a
    // raw error.
    let clone = match Pool::open(pool_dir).repo(name).adopt(clone_dir) {
        Ok(c) => c,
        Err(e) => {
            println!("clone {} is not adoptable: {e}", clone_dir.display());
            return Err(CliError::Operation("1 problem(s) found".into()));
        }
    };
    // adopt already verified the path exists, is a directory, and is a
    // git repo, so only the clean/commit checks remain.
    let mut problems: Vec<String> = Vec::new();
    if !clone.is_clean()? {
        problems.push(format!(
            "clone {} is not clean (tracked or untracked changes present)",
            clone.path().display()
        ));
    }
    if !clone.has_commit(commit)? {
        problems.push(format!(
            "clone {} does not contain commit {}",
            clone.path().display(),
            commit
        ));
    }
    for p in &problems {
        println!("{}", p);
    }
    if problems.is_empty() {
        Ok(())
    } else {
        Err(CliError::Operation(format!(
            "{} problem(s) found",
            problems.len()
        )))
    }
}

/// The repo's handle, or an error naming the missing mirror.
fn initialized_repo(pool_dir: &Path, name: &str) -> Result<RepoPool, CliError> {
    let repo = Pool::open(pool_dir).repo(name);
    if !repo.is_initialized() {
        return Err(CliError::Operation(format!(
            "mirror does not exist for {} in {} — use `add` first",
            name,
            pool_dir.display()
        )));
    }
    Ok(repo)
}

/// A full commit id, lowercased. Abbreviations are refused: a commit
/// handed between agents is named in full, and the pool would otherwise
/// have to guess which object a prefix means.
fn full_sha(commit: &str) -> Result<Sha, CliError> {
    let full = matches!(commit.len(), 40 | 64) && commit.chars().all(|c| c.is_ascii_hexdigit());
    if !full {
        return Err(CliError::Operation(format!(
            "{commit:?} is not a full commit SHA (40 or 64 hex digits)"
        )));
    }
    Ok(Sha::new(commit.to_ascii_lowercase()))
}

fn cmd_retain(
    clone_dir: &Path,
    pool_dir: &Path,
    name: &str,
    namespace: &str,
    commits: &[String],
) -> Result<(), CliError> {
    let repo = initialized_repo(pool_dir, name)?;
    let clone = repo.adopt(clone_dir)?;
    let revs: Vec<&str> = if commits.is_empty() {
        vec!["HEAD"]
    } else {
        commits.iter().map(String::as_str).collect()
    };
    // Resolve in the clone first: the library skips a commit the clone
    // lacks, and a typo must not read as success.
    let mut shas = Vec::with_capacity(revs.len());
    for rev in revs {
        let sha = clone.resolve(rev).map_err(|e| {
            CliError::Operation(format!("cannot resolve {rev:?} in the clone: {e}"))
        })?;
        shas.push(sha);
    }
    if !clone.is_clean()? {
        let _ = writeln!(
            io::stderr(),
            "warning: {} has uncommitted changes; only commits are retained",
            clone.path().display()
        );
    }
    repo.retain_commits(&clone, namespace, &shas)?;
    for sha in &shas {
        if !repo.retain_reachable_in_namespace(namespace, sha)? {
            return Err(CliError::Operation(format!(
                "{sha} was not retained under {namespace:?}"
            )));
        }
        println!("{sha}");
    }
    Ok(())
}

fn cmd_stage(
    clone_dir: &Path,
    pool_dir: &Path,
    name: &str,
    namespace: Option<&str>,
    commits: &[String],
) -> Result<(), CliError> {
    let shas = commits
        .iter()
        .map(|c| full_sha(c))
        .collect::<Result<Vec<_>, _>>()?;
    let repo = initialized_repo(pool_dir, name)?;
    let clone = repo.adopt(clone_dir)?;
    if let Some(namespace) = namespace {
        let count = clone.stage_retained_namespace(namespace)?;
        if count == 0 {
            let _ = writeln!(
                io::stderr(),
                "warning: nothing is retained under {namespace:?}"
            );
        }
        println!("{count}");
        return Ok(());
    }
    for sha in &shas {
        if !clone.stage_retained_commit(sha)? {
            return Err(CliError::Operation(format!(
                "the pool's mirror does not have {sha}: it must be retained first"
            )));
        }
        println!("{sha}");
    }
    Ok(())
}

/// What a push came to: the line to print, and whether it landed.
struct PushReport {
    line: String,
    landed: bool,
}

fn cmd_push(pool_dir: &Path, name: &str, commit: &str, branch: &str) -> Result<(), CliError> {
    let sha = full_sha(commit)?;
    let repo = initialized_repo(pool_dir, name)?;
    let report = push_report(&repo, &sha, branch)?;
    println!("{}", report.line);
    if !report.landed {
        return Err(CliError::Operation(format!(
            "{sha} was not pushed to {branch}"
        )));
    }
    // Idempotent, so a failure here is fixed by running the push again: it
    // reports already-at-tip and records the commit.
    repo.record_merged(&sha).map_err(|e| {
        CliError::Operation(format!(
            "{branch} is at {sha}, but recording it in the merge ledger failed \
             (run the push again to retry): {e}"
        ))
    })?;
    Ok(())
}

fn push_report(repo: &RepoPool, sha: &Sha, branch: &str) -> Result<PushReport, CliError> {
    let preflight = repo.preflight_push_retained(sha, branch)?;
    let Some(target_at) = preflight.target_at else {
        let url = repo.upstream_url()?;
        // `Pushed` also covers a branch another writer created at an
        // ancestor of `sha` after the preflight, which this push then
        // fast-forwarded; either way the branch is at `sha`.
        return Ok(
            match repo.push_retained_branch_to_remote(sha, &url, branch)? {
                RemotePushOutcome::Pushed { sha } => PushReport {
                    line: format!("created branch={branch} sha={sha}"),
                    landed: true,
                },
                RemotePushOutcome::AlreadyAtTarget { sha } => PushReport {
                    line: format!("already-at-tip branch={branch} sha={sha}"),
                    landed: true,
                },
                RemotePushOutcome::RefAlreadyExists { current_sha } => PushReport {
                    line: format!("ref-already-exists branch={branch} current={current_sha}"),
                    landed: false,
                },
                RemotePushOutcome::OtherGitError { reason } => PushReport {
                    line: format!("other-git-error branch={branch} reason={reason}"),
                    landed: false,
                },
            },
        );
    };
    if preflight.already_at_tip {
        return Ok(PushReport {
            line: format!("already-at-tip branch={branch} sha={sha}"),
            landed: true,
        });
    }
    if preflight.fast_forward_ok == Some(false) {
        return Ok(PushReport {
            line: format!("not-fast-forward branch={branch} current={target_at}"),
            landed: false,
        });
    }
    Ok(
        match repo.push_retained_to_upstream(sha, branch, &target_at)? {
            PushOutcome::Pushed {
                merged_sha,
                previous_tip,
            } => PushReport {
                line: format!("pushed branch={branch} sha={merged_sha} previous={previous_tip}"),
                landed: true,
            },
            PushOutcome::AlreadyAtTip { tip } => PushReport {
                line: format!("already-at-tip branch={branch} sha={tip}"),
                landed: true,
            },
            PushOutcome::LeaseStale { current_tip, .. } => PushReport {
                line: format!("lease-stale branch={branch} current={current_tip}"),
                landed: false,
            },
            PushOutcome::NotFastForward { current_tip } => PushReport {
                line: format!("not-fast-forward branch={branch} current={current_tip}"),
                landed: false,
            },
            PushOutcome::TargetBranchMissing => PushReport {
                line: format!("target-branch-missing branch={branch}"),
                landed: false,
            },
            PushOutcome::OtherGitError { reason } => PushReport {
                line: format!("other-git-error branch={branch} reason={reason}"),
                landed: false,
            },
        },
    )
}

fn cmd_drop(pool_dir: &Path, name: &str, namespace: &str) -> Result<(), CliError> {
    initialized_repo(pool_dir, name)?.drop_retained(namespace)?;
    Ok(())
}

fn cmd_reachable(pool_dir: &Path, name: &str, commit: &str) -> Result<(), CliError> {
    let sha = full_sha(commit)?;
    match initialized_repo(pool_dir, name)?.reachable(&sha)? {
        Reachable::Held => {
            println!("held");
            Ok(())
        }
        Reachable::NotHeld => {
            println!("not-held");
            Err(CliError::Operation(format!("the pool does not hold {sha}")))
        }
    }
}

fn cmd_status(pool_dir: &Path) -> Result<(), CliError> {
    if !pool_dir.exists() {
        return Err(CliError::Operation(format!(
            "pool directory {} does not exist",
            pool_dir.display()
        )));
    }
    let pool = Pool::open(pool_dir);
    let repos = pool.repos()?;
    if repos.is_empty() {
        println!("(no repos in pool)");
        return Ok(());
    }
    for repo in repos {
        let head = repo
            .resolve("HEAD")
            .map(|sha| {
                let s = sha.as_str();
                s[..s.len().min(12)].to_string()
            })
            .unwrap_or_else(|_| "(unreadable)".to_string());
        let slots = repo.recycled_slot_count()?;
        println!("{}  HEAD={}  recycled_slots={}", repo.name(), head, slots);
    }
    Ok(())
}

fn cmd_clean(pool_dir: &Path, name: Option<&str>) -> Result<(), CliError> {
    if !pool_dir.exists() {
        return Err(CliError::Operation(format!(
            "pool directory {} does not exist",
            pool_dir.display()
        )));
    }
    let pool = Pool::open(pool_dir);
    match name {
        Some(n) => pool.repo(n).clean()?,
        None => pool.clean_all()?,
    }
    Ok(())
}

fn cmd_sessions(session_id: &str, json: bool) -> Result<(), CliError> {
    let records = list_ownership(&state_dir(), session_id)?;
    if json {
        let out =
            serde_json::to_string(&records).map_err(|e| CliError::Operation(e.to_string()))?;
        println!("{}", out);
    } else {
        for r in &records {
            println!(
                "{}  pool={}  name={}  commit={}  acquired_at={}",
                r.dest.display(),
                r.pool_dir.display(),
                r.name,
                r.commit,
                r.acquired_at
            );
        }
    }
    Ok(())
}
