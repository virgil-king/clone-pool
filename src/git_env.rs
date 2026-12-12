//! Git subprocess environment shared by the pool and its test fixtures.

use std::process::Command;

/// Start every Git command here, before applying operation-specific
/// settings such as the object directories for a quarantined fetch.
pub(crate) fn git_command() -> Command {
    let mut cmd = Command::new("git");
    // Follow `git rev-parse --local-env-vars`, keeping GIT_CONFIG_COUNT
    // and GIT_CONFIG_PARAMETERS for command-line config. Drop namespace and
    // receive-pack quarantine state, which can affect ref transactions.
    for key in [
        "GIT_DIR",
        "GIT_COMMON_DIR",
        "GIT_WORK_TREE",
        "GIT_IMPLICIT_WORK_TREE",
        "GIT_PREFIX",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_SHALLOW_FILE",
        "GIT_GRAFT_FILE",
        "GIT_NO_REPLACE_OBJECTS",
        "GIT_REPLACE_REF_BASE",
        "GIT_CONFIG",
        "GIT_NAMESPACE",
        "GIT_QUARANTINE_PATH",
    ] {
        cmd.env_remove(key);
    }
    cmd
}
