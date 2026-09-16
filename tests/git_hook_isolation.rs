//! Guards the git hook override that `.cargo/config.toml` sets up, which
//! keeps a developer's personal hooks out of the repositories the tests
//! build as fixtures. That file explains the mechanism and its limits.
//!
//! The test installs a `pre-commit` that refuses every commit, reached the
//! way a personal one is — through `core.hooksPath` in a stand-in global
//! config — and commits across it. A negative control commits with the
//! override removed first, so the test fails loudly if the hook it installs
//! ever stops firing and leaves it passing for the wrong reason.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

/// The `[env]` block's variables, which the override travels in.
const OVERRIDE_VARS: [&str; 3] = ["GIT_CONFIG_COUNT", "GIT_CONFIG_KEY_0", "GIT_CONFIG_VALUE_0"];

/// Run git inside `repo` with `gitconfig` standing in for the global
/// config, mimicking a developer whose config the fixtures inherit.
/// With `scrubbed` false the override is stripped from the child, leaving
/// the stand-in config to take effect as it would on a bare machine.
fn git(repo: &Path, gitconfig: &Path, scrubbed: bool, args: &[&str]) -> Output {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", gitconfig);
    if !scrubbed {
        for var in OVERRIDE_VARS {
            cmd.env_remove(var);
        }
    }
    cmd.output().unwrap()
}

#[test]
fn a_global_hooks_path_does_not_reach_the_fixtures() {
    for var in OVERRIDE_VARS {
        assert!(
            std::env::var(var).is_ok(),
            "{var} is unset, so a personal git hook can reach the fixtures. \
             The override lives in the [env] block of .cargo/config.toml and \
             reaches the tests only when cargo is invoked from inside the \
             repository — `--manifest-path` from elsewhere misses it. If the \
             surrounding environment sets GIT_CONFIG_* itself, it keeps those \
             slots and the override cannot apply."
        );
    }

    let tmp = tempfile::TempDir::new().unwrap();

    let hooks = tmp.path().join("hooks");
    fs::create_dir_all(&hooks).unwrap();
    let hook = hooks.join("pre-commit");
    fs::write(
        &hook,
        "#!/bin/sh\necho 'personal hook refuses this commit' >&2\nexit 1\n",
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    let gitconfig = tmp.path().join("gitconfig");
    fs::write(
        &gitconfig,
        format!("[core]\n\thooksPath = {}\n", hooks.display()),
    )
    .unwrap();

    let repo = tmp.path().join("repo");
    fs::create_dir_all(&repo).unwrap();
    for args in [
        &["init", "--initial-branch=master", "."][..],
        &["config", "user.email", "test@clone-pool.invalid"][..],
        &["config", "user.name", "clone-pool tests"][..],
    ] {
        let out = git(&repo, &gitconfig, true, args);
        assert!(out.status.success(), "fixture setup failed: git {args:?}");
    }

    // Negative control: without the override the stand-in hook must reject
    // the commit. If it does not, the hook is unreachable — an unset
    // executable bit, a mistyped key, a temp path carrying a git-config
    // metacharacter — and the assertions below would pass for free.
    fs::write(repo.join("a"), "a").unwrap();
    let out = git(&repo, &gitconfig, true, &["add", "."]);
    assert!(out.status.success(), "git add failed: {}", stderr(&out));
    let uncontrolled = git(&repo, &gitconfig, false, &["commit", "-m", "control"]);
    assert!(
        !uncontrolled.status.success(),
        "the pre-commit hook this test installs did not fire even with the \
         override stripped, so the test can no longer tell whether the \
         override is doing anything. Check that the hook at {} is executable \
         and that the stand-in config names it.",
        hook.display()
    );

    // Two commits: a root commit, which a hook keyed on the current branch
    // can miss, and a commit onto a branch with history — the shape the
    // fixtures rely on.
    for (file, message) in [("a", "first"), ("b", "second")] {
        fs::write(repo.join(file), file).unwrap();
        let out = git(&repo, &gitconfig, true, &["add", "."]);
        assert!(out.status.success(), "git add failed: {}", stderr(&out));
        let out = git(&repo, &gitconfig, true, &["commit", "-m", message]);
        assert!(
            out.status.success(),
            "a global core.hooksPath reached a fixture repository, so the \
             suite's result depends on the developer's git config. The \
             override in .cargo/config.toml is meant to stop that; it applies \
             when cargo is invoked from inside the repository, and needs git \
             2.31 or newer.\ngit commit said: {}",
            stderr(&out)
        );
    }
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).trim().to_string()
}
