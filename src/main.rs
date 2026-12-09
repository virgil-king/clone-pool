//! CLI for managing a clone pool.

use clap::{Parser, Subcommand};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clone_pool::{clear_ownership, list_ownership, record_ownership, OwnershipRecord, Pool};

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
        /// Session id to clear ownership for. Must match the id passed to `acquire`.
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
    repo.allocate(dest, commit)?;
    if let Some(session_id) = session {
        let absolute_dest = dest
            .canonicalize()
            .or_else(|_| std::env::current_dir().map(|cwd| cwd.join(dest)))?;
        let record = OwnershipRecord::new(
            pool_dir.to_path_buf(),
            name.to_string(),
            absolute_dest,
            commit.to_string(),
        );
        let record_dest = record.dest.clone();
        record_ownership(&state_dir(), session_id, record).map_err(|e| {
            CliError::Operation(format!(
                "clone allocated at {} but ownership could not be recorded \
                 (it will NOT be tracked for release): {e}",
                record_dest.display()
            ))
        })?;
    }
    Ok(())
}

fn cmd_release(
    clone_dir: &Path,
    pool_dir: &Path,
    name: &str,
    session: Option<&str>,
) -> Result<(), CliError> {
    if let Some(session_id) = session {
        let absolute_clone_dir = clone_dir
            .canonicalize()
            .or_else(|_| std::env::current_dir().map(|cwd| cwd.join(clone_dir)))?;
        Pool::open(pool_dir)
            .repo(name)
            .adopt(clone_dir)?
            .release()?;
        clear_ownership(&state_dir(), session_id, &absolute_clone_dir)?;
    } else {
        Pool::open(pool_dir)
            .repo(name)
            .adopt(clone_dir)?
            .release()?;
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
