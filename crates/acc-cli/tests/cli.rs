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
        "race",
        "sessions",
        "worktree",
        "checkpoint",
        "watch",
        "policy",
        "skills",
        "mcp",
        "usage",
        "fan-in",
        "ssh",
        "decode",
        "script",
        "test",
    ] {
        assert!(stdout.contains(cmd), "missing subcommand {cmd} in:\n{stdout}");
    }

    let list = acc().args(["test", "--list"]).output().expect("acc test --list");
    assert!(list.status.success());
    let list_out = String::from_utf8_lossy(&list.stdout);
    assert!(list_out.contains("host.worktree"));
    assert!(list_out.contains("host.accounts"));
    assert!(list_out.contains("attach_replay_snapshot"));
    assert!(list_out.contains("plan_progress"));
    assert!(list_out.contains("http_mcp"));
    assert!(list_out.contains("session_mcp"));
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

#[test]
fn skills_validate_reports_ok_and_errors() {
    let mut ok_child = acc()
        .args(["skills", "validate", "my-skill"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("validate");
    ok_child
        .stdin
        .take()
        .unwrap()
        .write_all(b"---\nname: my-skill\ndescription: Does useful things\n---\n# Body\n")
        .unwrap();
    let ok = ok_child.wait_with_output().unwrap();
    assert!(ok.status.success(), "{ok:?}");

    let mut bad_child = acc()
        .args(["skills", "validate", "my-skill", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("validate bad");
    bad_child
        .stdin
        .take()
        .unwrap()
        .write_all(b"no frontmatter here\n")
        .unwrap();
    let bad = bad_child.wait_with_output().unwrap();
    assert!(!bad.status.success());
    let issues: serde_json::Value = serde_json::from_slice(&bad.stdout).expect("issues json");
    assert!(!issues.as_array().unwrap().is_empty());
}

#[cfg(unix)]
#[test]
fn skills_and_mcp_round_trip_with_isolated_home() {
    let base = std::env::temp_dir().join(format!("acc-cli-loadout-{}", std::process::id()));
    let home = base.join("home");
    let proj = base.join("proj");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&proj).unwrap();
    let proj_str = proj.to_str().unwrap();

    for args in [
        vec![
            "skills",
            "write",
            "demo-skill",
            "--template",
            "Demo skill",
            "--project",
            proj_str,
        ],
        vec![
            "skills",
            "link",
            "demo-skill",
            "--harness",
            "claude",
            "--project",
            proj_str,
        ],
        vec!["skills", "list", "--project", proj_str, "--json"],
        vec!["skills", "read", "demo-skill", "--project", proj_str],
        vec![
            "skills",
            "unlink",
            "demo-skill",
            "--harness",
            "claude",
            "--project",
            proj_str,
        ],
        vec!["skills", "remove", "demo-skill", "--project", proj_str],
    ] {
        let out = acc().env("HOME", &home).args(&args).output().unwrap();
        assert!(
            out.status.success(),
            "args={args:?}\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    for args in [
        vec![
            "mcp",
            "upsert",
            "claude",
            "--name",
            "echo_srv",
            "--command",
            "echo",
            "--arg",
            "hi",
            "--project",
            proj_str,
        ],
        vec!["mcp", "copy", "claude", "pi", "echo_srv", "--project", proj_str],
        vec!["mcp", "disable", "pi", "echo_srv", "--project", proj_str],
        vec!["mcp", "enable", "pi", "echo_srv", "--project", proj_str],
        vec!["mcp", "list", "--project", proj_str, "--json"],
        vec!["mcp", "remove", "claude", "echo_srv", "--project", proj_str],
        vec!["mcp", "remove", "pi", "echo_srv", "--project", proj_str],
    ] {
        let out = acc().env("HOME", &home).args(&args).output().unwrap();
        assert!(
            out.status.success(),
            "args={args:?}\nstdout={}\nstderr={}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let _ = std::fs::remove_dir_all(&base);
}

#[cfg(unix)]
#[test]
fn host_tier_conformance_suite_passes_locally() {
    let fake_home = std::env::temp_dir().join(format!("acc-cli-home-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&fake_home);
    let out = acc()
        .env("HOME", &fake_home)
        .args(["test", "--tier", "host", "--json"])
        .output()
        .expect("run acc test --tier host");
    let _ = std::fs::remove_dir_all(&fake_home);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "host tier failed:\nstdout:\n{stdout}\nstderr:\n{stderr}"
    );
    let report: serde_json::Value = serde_json::from_str(&stdout).expect("report json");
    assert_eq!(report["failed"], 0, "{report}");
    assert!(report["passed"].as_u64().unwrap() >= 8, "{report}");
}

#[test]
fn race_status_reveal_and_pick_work_offline() {
    let dir = std::env::temp_dir().join(format!("acc-cli-race-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let dir_str = dir.to_str().unwrap();

    let manifest = serde_json::json!({
        "schema_version": 1,
        "race_id": "race-offline-1",
        "created_at_ms": 1700000000000u64,
        "cwd": "/tmp",
        "host_dest": "localhost",
        "blind": true,
        "revealed": false,
        "prompt": "Fix bug",
        "verify_timeout_sec": 60,
        "timeout_sec": 120,
        "concurrency": 2,
        "use_worktree": true,
        "candidates": [
            {
                "id": "claude-opus",
                "label": "Claude Opus",
                "blind_slot": 1,
                "blind_label": "Candidate B",
                "harness": "claude",
                "requested_model": "opus",
                "resolved_model": "claude-opus-5-6",
                "status": "done",
                "wall_clock_ms": 4200,
                "turns": 1,
                "diff_files": 1,
                "diff_added": 12,
                "diff_removed": 3,
                "record_dir": "/tmp/r1"
            },
            {
                "id": "codex-astra",
                "label": "Codex Astra",
                "blind_slot": 0,
                "blind_label": "Candidate A",
                "harness": "codex",
                "requested_model": "gpt-6.3-astra",
                "resolved_model": "gpt-6.3-astra",
                "status": "done",
                "wall_clock_ms": 3100,
                "turns": 1,
                "diff_files": 1,
                "diff_added": 8,
                "diff_removed": 1,
                "record_dir": "/tmp/r2"
            }
        ]
    });
    std::fs::write(
        dir.join("race.json"),
        serde_json::to_string_pretty(&manifest).unwrap(),
    )
    .unwrap();

    // 1. Blind status --json must hide model/harness identities.
    let status = acc()
        .args(["race", "status", dir_str, "--json"])
        .output()
        .unwrap();
    assert!(status.status.success(), "{status:?}");
    let status_txt = String::from_utf8_lossy(&status.stdout);
    assert!(!status_txt.contains("claude-opus"), "leaked id: {status_txt}");
    assert!(
        !status_txt.contains("gpt-6.3-astra"),
        "leaked model: {status_txt}"
    );
    assert!(status_txt.contains("Candidate A"));

    // 2. Pick by blind slot letter `A` -> resolves to `codex-astra` and reveals.
    let pick = acc()
        .args(["race", "pick", dir_str, "A", "--json"])
        .output()
        .unwrap();
    assert!(pick.status.success(), "{pick:?}");
    let picked: serde_json::Value = serde_json::from_slice(&pick.stdout).unwrap();
    assert_eq!(picked["revealed"], true);
    assert_eq!(picked["picked"]["candidate_id"], "codex-astra");

    // 3. Reveal is idempotent.
    let rev = acc()
        .args(["race", "reveal", dir_str, "--json"])
        .output()
        .unwrap();
    assert!(rev.status.success(), "{rev:?}");
    let rev_json: serde_json::Value = serde_json::from_slice(&rev.stdout).unwrap();
    assert_eq!(rev_json["candidates"].as_array().unwrap().len(), 2);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn flow_init_validate_dry_run_and_local_shell_flow() {
    let dir = std::env::temp_dir().join(format!("acc-cli-flow-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let spec_path = dir.join("swarm.yaml");
    let spec_str = spec_path.to_str().unwrap();

    // 1. Generate preset YAML.
    let init = acc()
        .args(["flow", "init", "plan-decompose-swarm", "-o", spec_str])
        .output()
        .unwrap();
    assert!(init.status.success(), "{init:?}");
    assert!(spec_path.exists());

    // 2. Validate generated YAML.
    let val = acc().args(["flow", "validate", spec_str]).output().unwrap();
    assert!(val.status.success(), "{val:?}");
    let val_out = String::from_utf8_lossy(&val.stdout);
    assert!(val_out.contains("workflow: plan-decompose-swarm"), "{val_out}");
    assert!(
        val_out.contains("map swarm over steps.decompose.json.subtasks"),
        "{val_out}"
    );

    // 3. Dry-run with required input emits initial Claude plan action as JSON.
    let dry = acc()
        .args([
            "flow",
            "run",
            spec_str,
            "--input",
            "task=Add PKCE",
            "--dry-run",
            "--json",
        ])
        .output()
        .unwrap();
    assert!(dry.status.success(), "{dry:?}");
    let actions: serde_json::Value = serde_json::from_slice(&dry.stdout).unwrap();
    assert_eq!(actions.as_array().unwrap().len(), 1);
    assert_eq!(actions[0]["step_id"], "plan");
    assert_eq!(actions[0]["harness"], "claude");

    // 4. Execute a real local shell+map workflow and inspect via `acc flow status` (Unix `sh`).
    #[cfg(unix)]
    {
        let local_spec = dir.join("local.yaml");
        std::fs::write(
            &local_spec,
            r#"
name: cli-local-demo
root:
  kind: sequence
  id: main
  steps:
    - kind: shell
      id: list
      command: 'printf ''["x","y"]'''
      output: json
    - kind: map
      id: workers
      items_from: steps.list.json
      body:
        kind: shell
        id: echo_one
        command: "printf 'item={{item}}'"
"#,
        )
        .unwrap();
        let run_out_dir = dir.join("run-out");
        let run = acc()
            .args([
                "flow",
                "run",
                local_spec.to_str().unwrap(),
                dir.to_str().unwrap(),
                "--out",
                run_out_dir.to_str().unwrap(),
                "--yes",
            ])
            .output()
            .unwrap();
        assert!(
            run.status.success(),
            "stdout={}\nstderr={}",
            String::from_utf8_lossy(&run.stdout),
            String::from_utf8_lossy(&run.stderr)
        );

        let status = acc()
            .args(["flow", "status", run_out_dir.to_str().unwrap(), "--json"])
            .output()
            .unwrap();
        assert!(status.status.success(), "{status:?}");
        let report: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
        assert_eq!(report["status"], "completed");
    }

    let _ = std::fs::remove_dir_all(&dir);
}
