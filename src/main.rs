//! CLI for managing a clone pool.

use clap::{Parser, Subcommand};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clone_pool::{
    allocate, clean_clones, clones_dir, discard_changes, ensure_branch, release, repo_dir,
    resolve_commit, shallow_clone, template_dir, validate_clones,
};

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
    /// Initialize a template repo in the pool from a source URL or local path.
    Add {
        /// Root of the pool directory.
        pool_dir: PathBuf,
        /// Name of the repo within the pool.
        name: String,
        /// Source URL or local path to clone from.
        url: String,
        /// Branch to clone. Defaults to the source's default branch.
        #[arg(long)]
        branch: Option<String>,
    },

    /// Ensure the template has a branch, fetching it if missing. Prints the resolved SHA.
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
        /// Destination path for the clone. Must not already exist; parent must exist.
        dest: PathBuf,
        /// Commit SHA the clone should be checked out to.
        #[arg(long)]
        commit: String,
    },

    /// Return a clone to the pool's recycled slots.
    Release {
        /// Path to the clone to release.
        clone_dir: PathBuf,
        pool_dir: PathBuf,
        name: String,
    },

    /// Hard-reset and clean a clone. Throws away all uncommitted work.
    Discard { clone_dir: PathBuf },

    /// Check that a clone is clean and contains --commit. Exits 1 if problems found.
    Validate {
        clone_dir: PathBuf,
        #[arg(long)]
        commit: String,
    },

    /// Show each repo's template HEAD and recycled slot count.
    Status { pool_dir: PathBuf },

    /// Remove recycled slots for a repo (or all repos if <name> omitted).
    Clean {
        pool_dir: PathBuf,
        name: Option<String>,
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
        } => cmd_acquire(&pool_dir, &name, &dest, &commit),
        Command::Release {
            clone_dir,
            pool_dir,
            name,
        } => cmd_release(&clone_dir, &pool_dir, &name),
        Command::Discard { clone_dir } => {
            discard_changes(&clone_dir)?;
            Ok(())
        }
        Command::Validate { clone_dir, commit } => cmd_validate(&clone_dir, &commit),
        Command::Status { pool_dir } => cmd_status(&pool_dir),
        Command::Clean { pool_dir, name } => cmd_clean(&pool_dir, name.as_deref()),
    }
}

fn cmd_add(pool_dir: &Path, name: &str, url: &str, branch: Option<&str>) -> Result<(), CliError> {
    let rd = repo_dir(pool_dir, name);
    let template = template_dir(&rd);
    if template.exists() {
        return Err(CliError::Operation(format!(
            "template already exists at {}",
            template.display()
        )));
    }
    std::fs::create_dir_all(&rd)?;
    shallow_clone(url, &template, branch)?;
    let sha = resolve_commit(&template, branch.unwrap_or("HEAD"))?;
    println!("{}", sha);
    Ok(())
}

fn cmd_ensure(pool_dir: &Path, name: &str, branch: &str) -> Result<(), CliError> {
    let rd = repo_dir(pool_dir, name);
    if !template_dir(&rd).exists() {
        return Err(CliError::Operation(format!(
            "template does not exist at {} — use `add` first",
            template_dir(&rd).display()
        )));
    }
    let sha = ensure_branch(&rd, branch)?;
    println!("{}", sha);
    Ok(())
}

fn cmd_acquire(pool_dir: &Path, name: &str, dest: &Path, commit: &str) -> Result<(), CliError> {
    let rd = repo_dir(pool_dir, name);
    if !template_dir(&rd).exists() {
        return Err(CliError::Operation(format!(
            "template does not exist at {} — use `add` first",
            template_dir(&rd).display()
        )));
    }
    allocate(&rd, dest, commit)?;
    Ok(())
}

fn cmd_release(clone_dir: &Path, pool_dir: &Path, name: &str) -> Result<(), CliError> {
    let rd = repo_dir(pool_dir, name);
    release(clone_dir, &rd)?;
    Ok(())
}

fn cmd_validate(clone_dir: &Path, commit: &str) -> Result<(), CliError> {
    // Use the single-clone form: parent + single child name.
    let parent = clone_dir.parent().ok_or_else(|| {
        CliError::Operation(format!(
            "clone path {} has no parent directory",
            clone_dir.display()
        ))
    })?;
    let name = clone_dir
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| {
            CliError::Operation(format!(
                "clone path {} has no file name",
                clone_dir.display()
            ))
        })?;
    let problems = validate_clones(parent, &[(name, commit)])?;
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
    let mut entries: Vec<_> = std::fs::read_dir(pool_dir)?
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
        .filter(|e| template_dir(&e.path()).exists())
        .collect();
    entries.sort_by_key(|e| e.file_name());

    if entries.is_empty() {
        println!("(no repos in pool)");
        return Ok(());
    }

    for entry in entries {
        let name = entry.file_name().to_string_lossy().to_string();
        let rd = entry.path();
        let head = resolve_commit(&template_dir(&rd), "HEAD")
            .map(|s| s[..s.len().min(12)].to_string())
            .unwrap_or_else(|_| "(unreadable)".to_string());
        let cd = clones_dir(&rd);
        let slots = if cd.exists() {
            std::fs::read_dir(&cd)?
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().map(|t| t.is_dir()).unwrap_or(false))
                .count()
        } else {
            0
        };
        println!("{}  HEAD={}  recycled_slots={}", name, head, slots);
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
    match name {
        Some(n) => clean_clones(&repo_dir(pool_dir, n))?,
        None => {
            for entry in std::fs::read_dir(pool_dir)? {
                let entry = entry?;
                if !entry.file_type()?.is_dir() {
                    continue;
                }
                let rd = entry.path();
                // Only operate on real repo dirs (those with a template
                // subdirectory). Anything else in the pool is ignored.
                if template_dir(&rd).exists() {
                    clean_clones(&rd)?;
                }
            }
        }
    }
    Ok(())
}
