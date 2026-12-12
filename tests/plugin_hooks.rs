//! Drives the plugin's hook scripts (`plugin/scripts/*.sh`) with the JSON
//! payloads Claude Code / Codex send, against the built `clone-pool` binary.
//! Covers per-agent ownership: the main agent and each subagent own clones
//! under distinct owner ids, so neither's stop hook blocks on the other's.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

fn script(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("plugin/scripts")
        .join(name)
}

/// `PATH` with the built `clone-pool` binary's directory first.
fn path_with_binary() -> String {
    let bin_dir = Path::new(env!("CARGO_BIN_EXE_clone-pool"))
        .parent()
        .unwrap();
    format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

fn run_hook(name: &str, state_dir: &Path, path: &str, stdin: &str) -> Output {
    let mut child = Command::new("bash")
        .arg(script(name))
        .env("PATH", path)
        .env("CLONE_POOL_STATE_DIR", state_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

fn additional_context(out: &Output) -> String {
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    v["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .to_string()
}

mod common;

fn seed(h: &common::Harness, state: &Path, owner: &str, dest: &Path) {
    h.pool()
        .repo("alpha")
        .allocate_for_session(dest, h.anchor(), state, owner)
        .unwrap();
}

#[test]
fn session_start_gives_main_agent_its_session_id() {
    let tmp = tempfile::TempDir::new().unwrap();
    let out = run_hook(
        "session-start.sh",
        tmp.path(),
        &path_with_binary(),
        r#"{"hook_event_name":"SessionStart","session_id":"sess1"}"#,
    );
    assert!(out.status.success());
    assert!(additional_context(&out).contains("owner id for this agent: sess1\n"));
}

#[test]
fn subagent_start_gives_subagent_its_own_owner_id() {
    let tmp = tempfile::TempDir::new().unwrap();
    let out = run_hook(
        "session-start.sh",
        tmp.path(),
        &path_with_binary(),
        r#"{"hook_event_name":"SubagentStart","session_id":"sess1","agent_id":"a1b2"}"#,
    );
    assert!(out.status.success());
    assert!(additional_context(&out).contains("owner id for this subagent: sess1--agent-a1b2\n"));
}

/// A `PATH` holding only `bash` (which `run_hook` resolves through the
/// child's `PATH`) and the non-builtin tools the scripts use — `jq`,
/// `dirname`, `cat` — and no `clone-pool`.
fn path_without_clone_pool(dir: &Path) -> String {
    for tool in ["bash", "jq", "dirname", "cat"] {
        let found = Command::new("bash")
            .args(["-c", &format!("command -v {tool}")])
            .output()
            .unwrap();
        let target = String::from_utf8(found.stdout).unwrap();
        std::os::unix::fs::symlink(target.trim(), dir.join(tool)).unwrap();
    }
    dir.display().to_string()
}

#[test]
fn start_hook_keys_on_agent_id_not_event_name() {
    // Any start payload naming an agent is about a subagent, so a
    // SessionStart that carries an agent_id must not announce the parent's id.
    let tmp = tempfile::TempDir::new().unwrap();
    let out = run_hook(
        "session-start.sh",
        tmp.path(),
        &path_with_binary(),
        r#"{"hook_event_name":"SessionStart","session_id":"sess1","agent_id":"a1b2"}"#,
    );
    assert!(out.status.success());
    assert!(additional_context(&out).contains("owner id for this subagent: sess1--agent-a1b2\n"));
}

#[test]
fn start_hook_is_silent_without_clone_pool() {
    let tools = tempfile::TempDir::new().unwrap();
    let restricted = path_without_clone_pool(tools.path());
    let payload = r#"{"hook_event_name":"SessionStart","session_id":"sess1"}"#;

    // Positive control: the same restricted PATH plus clone-pool speaks up.
    let bin_dir = Path::new(env!("CARGO_BIN_EXE_clone-pool"))
        .parent()
        .unwrap();
    let with_binary = format!("{}:{restricted}", bin_dir.display());
    let out = run_hook("session-start.sh", tools.path(), &with_binary, payload);
    assert!(
        !out.stdout.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let out = run_hook("session-start.sh", tools.path(), &restricted, payload);
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
    assert!(out.stderr.is_empty());
}

#[test]
fn start_hook_is_silent_for_unusable_ids() {
    let tmp = tempfile::TempDir::new().unwrap();
    for payload in [
        "not json",
        r#"{"hook_event_name":"SubagentStart","session_id":"sess1"}"#,
        r#"{"hook_event_name":"SubagentStart","session_id":"sess1","agent_id":"../x"}"#,
        r#"{"hook_event_name":"SessionStart","session_id":"a/b"}"#,
        r#"{"hook_event_name":"SessionStart","session_id":"--help"}"#,
        r#"{"hook_event_name":"SessionStart","session_id":"x--agent-y"}"#,
        r#"{"hook_event_name":"SessionStart","session_id":"it's"}"#,
    ] {
        let out = run_hook("session-start.sh", tmp.path(), &path_with_binary(), payload);
        assert!(out.status.success(), "payload {payload}");
        assert!(out.stdout.is_empty(), "payload {payload}");
        assert!(out.stderr.is_empty(), "payload {payload}");
    }
}

#[test]
fn stop_hooks_only_block_on_the_finishing_agents_own_clones() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = tmp.path().join("state");
    let main_dest = tmp.path().join("main-dest");
    let sub_dest = tmp.path().join("sub-dest");
    let h = common::Harness::setup(0);
    seed(&h, &state, "sess1", &main_dest);
    seed(&h, &state, "sess1--agent-a1b2", &sub_dest);
    let path = path_with_binary();

    let main_stop = run_hook(
        "stop-guard.sh",
        &state,
        &path,
        r#"{"hook_event_name":"Stop","session_id":"sess1"}"#,
    );
    assert_eq!(main_stop.status.code(), Some(2));
    let msg = String::from_utf8_lossy(&main_stop.stderr);
    assert!(msg.contains(main_dest.to_str().unwrap()));
    assert!(!msg.contains(sub_dest.to_str().unwrap()), "{msg}");
    assert!(msg.contains("--session 'sess1'"), "{msg}");

    let sub_stop = run_hook(
        "stop-guard.sh",
        &state,
        &path,
        r#"{"hook_event_name":"SubagentStop","session_id":"sess1","agent_id":"a1b2"}"#,
    );
    assert_eq!(sub_stop.status.code(), Some(2));
    let msg = String::from_utf8_lossy(&sub_stop.stderr);
    assert!(msg.contains(sub_dest.to_str().unwrap()));
    assert!(!msg.contains(main_dest.to_str().unwrap()), "{msg}");
    assert!(msg.contains("--session 'sess1--agent-a1b2'"), "{msg}");

    let other_sub = run_hook(
        "stop-guard.sh",
        &state,
        &path,
        r#"{"hook_event_name":"SubagentStop","session_id":"sess1","agent_id":"zz9"}"#,
    );
    assert_eq!(other_sub.status.code(), Some(0));
    assert!(other_sub.stderr.is_empty());

    h.pool().repo("alpha").discard(&main_dest).unwrap();
    seed(&h, &state, "Carol", &main_dest);
    let stop = |id| {
        run_hook(
            "stop-guard.sh",
            &state,
            &path,
            &serde_json::json!({"hook_event_name":"Stop","session_id":id}).to_string(),
        )
    };
    assert!(stop("sess1").status.success());
    assert_eq!(stop("Carol").status.code(), Some(2));
}

#[test]
fn stop_hook_fails_open_silently() {
    let tmp = tempfile::TempDir::new().unwrap();
    let state = tmp.path().join("state");
    let h = common::Harness::setup(0);
    seed(&h, &state, "sess1", &tmp.path().join("dest"));
    let tools = tempfile::TempDir::new().unwrap();
    for (path, payload) in [
        (path_with_binary(), "not json"),
        (path_with_binary(), r#"{"hook_event_name":"Stop"}"#),
        (
            path_with_binary(),
            r#"{"hook_event_name":"SubagentStop","session_id":"sess1","agent_id":"a/b"}"#,
        ),
        (
            path_with_binary(),
            r#"{"hook_event_name":"Stop","session_id":"--help"}"#,
        ),
        (
            path_with_binary(),
            r#"{"hook_event_name":"Stop","session_id":"a/b"}"#,
        ),
        (
            path_without_clone_pool(tools.path()),
            r#"{"hook_event_name":"Stop","session_id":"sess1"}"#,
        ),
    ] {
        let out = run_hook("stop-guard.sh", &state, &path, payload);
        assert_eq!(out.status.code(), Some(0), "payload {payload}");
        assert!(out.stderr.is_empty(), "payload {payload}");
    }
}
