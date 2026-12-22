//! End-to-end tests of the `acc` CLI binary: argument parsing, fixture
//! decoding across all protocols, policy/keygen offline helpers, and local
//! detached host commands.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::io::Write as _;
use std::process::{Command, Stdio};

fn acc() -> Command {
    Command::new(env!("CARGO_BIN_EXE_acc"))
}

#[test]
fn help_lists_core_subcommands() {
    let out = acc().arg("--help").output().expect("run acc --help");
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    for cmd in [
        "doctor",
        "harnesses",
        "accounts",
        "run",
        "sessions",
        "worktree",
        "checkpoint",
        "watch",
        "policy",
        "usage",
        "fan-in",
        "ssh",
        "decode",
        "script",
    ] {
        assert!(stdout.contains(cmd), "missing subcommand {cmd} in:\n{stdout}");
    }
}

#[test]
fn decode_replays_claude_and_acp_fixtures() {
    let claude_fixture = include_str!("../../acc-core/tests/fixtures/claude/hi-and-controls.ndjson");
    let mut child = acc()
        .args(["decode", "claude", "--transcript"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn decode");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(claude_fixture.as_bytes())
        .unwrap();
    let out = child.wait_with_output().expect("wait");
    assert!(out.status.success(), "{out:?}");
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).expect("transcript json");
    assert!(
        v.get("items")
            .and_then(|i| i.as_array())
            .is_some_and(|a| !a.is_empty()),
        "{v}"
    );

    let acp_fixture = include_str!("../../acc-core/tests/fixtures/acp/cursor-2026.10.01.out.ndjson");
    let mut child = acc()
        .args(["decode", "cursor", "--fail-on-unrecognized"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn decode cursor");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(acp_fixture.as_bytes())
        .unwrap();
    let out = child.wait_with_output().expect("wait");
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!out.stdout.is_empty());
}

#[test]
fn ssh_keygen_and_policy_test_work_offline() {
    let kg = acc()
        .args(["ssh", "keygen", "--comment", "ci@test"])
        .output()
        .expect("keygen");
    assert!(kg.status.success());
    let v: serde_json::Value = serde_json::from_slice(&kg.stdout).expect("keygen json");
    assert!(v["public_key"].as_str().unwrap().starts_with("ssh-ed25519 "));
    assert!(
        v["private_key"]
            .as_str()
            .unwrap()
            .contains("BEGIN OPENSSH PRIVATE KEY")
    );

    let pol = acc()
        .args([
            "policy",
            "test",
            "--rule",
            r#"{"decision":"allow","tool":"shell","command":"git status"}"#,
            "--request",
            r#"{"tool":"Bash","kind":"shell","command":"git status -s","paths":[]}"#,
        ])
        .output()
        .expect("policy test");
    assert!(pol.status.success());
    let v: serde_json::Value = serde_json::from_slice(&pol.stdout).expect("policy json");
    assert_eq!(v["decision"], "allow");
    assert_eq!(v["rule_index"], 0);
}

#[cfg(unix)]
#[test]
fn sessions_usage_and_script_work_with_isolated_home() {
    let base = std::env::temp_dir().join(format!("acc-cli-e2e-{}", std::process::id()));
    let home = base.join("home");
    std::fs::create_dir_all(&home).unwrap();

    let sessions = acc()
        .env("HOME", &home)
        .args(["sessions", "list", "--json"])
        .output()
        .unwrap();
    assert!(sessions.status.success(), "{sessions:?}");
    let listed: serde_json::Value = serde_json::from_slice(&sessions.stdout).unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 0);

    let usage = acc()
        .env("HOME", &home)
        .args(["usage", "--json"])
        .output()
        .unwrap();
    assert!(usage.status.success(), "{usage:?}");

    let script = acc().args(["script", "probe"]).output().unwrap();
    assert!(script.status.success());
    assert!(String::from_utf8_lossy(&script.stdout).contains("command -v"));

    let _ = std::fs::remove_dir_all(&base);
}
