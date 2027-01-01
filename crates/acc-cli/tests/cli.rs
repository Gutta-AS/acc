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

#[cfg(unix)]
#[test]
fn keygen_writes_an_owner_only_private_key() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = std::env::temp_dir().join(format!("acc-cli-keygen-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let existing = dir.join("existing");
    std::fs::write(&existing, "old").unwrap();
    std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o644)).unwrap();
    for path in [dir.join("new"), existing] {
        let out = acc()
            .args(["ssh", "keygen", "--out-private"])
            .arg(&path)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600, "{}", path.display());
        let key = std::fs::read_to_string(&path).unwrap();
        assert!(key.starts_with("-----BEGIN OPENSSH PRIVATE KEY-----"));
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// `acc run` against a stand-in for Claude Code: a script speaking just
/// enough of its protocol, in a `HOME` of its own.
#[cfg(unix)]
mod run {
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::path::PathBuf;
    use std::process::{Child, Command, Output, Stdio};
    use std::time::Duration;

    use super::acc;

    /// Answers control requests at once and each prompt after a moment.
    /// Leaves its pid in `$HOME/pids`.
    const FAKE_CLAUDE: &str = r#"#!/bin/sh
echo $$ >> "$HOME/pids"
while IFS= read -r line; do
  case "$line" in
    *'"type":"control_request"'*)
      id=$(printf '%s\n' "$line" | sed 's/.*"request_id":"\([^"]*\)".*/\1/')
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$id" ;;
    *'"type":"user"'*)
      echo '{"type":"system","subtype":"init","cwd":"/","session_id":"5f3c1a52-8a3e-4c1e-9d47-2b6f0e9a7c11","tools":[],"mcp_servers":[],"model":"m","permissionMode":"default"}'
      sleep 0.5
      echo '{"type":"result","subtype":"success","is_error":false,"result":"hi","session_id":"5f3c1a52-8a3e-4c1e-9d47-2b6f0e9a7c11"}' ;;
  esac
done
"#;

    struct Env {
        home: PathBuf,
    }

    impl Env {
        fn new(name: &str) -> Self {
            use std::os::unix::fs::PermissionsExt as _;
            let home = std::env::temp_dir().join(format!("acc-cli-run-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&home);
            std::fs::create_dir_all(&home).unwrap();
            let fake = home.join("fake-claude");
            std::fs::write(&fake, FAKE_CLAUDE).unwrap();
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
            Self { home }
        }

        /// `acc run <args> --json`, bounded so that a hang fails the test.
        fn run(&self, args: &[&str]) -> Command {
            let mut cmd = acc();
            cmd.env("HOME", &self.home)
                .arg("run")
                .args(args)
                .args(["--json", "--timeout", "20"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            cmd
        }

        fn launch(&self, args: &[&str]) -> Command {
            let mut cmd = self.run(&["claude"]);
            cmd.arg(&self.home)
                .arg("--program")
                .arg(self.home.join("fake-claude"));
            cmd.args(args);
            cmd
        }

        fn started(&self) -> Vec<String> {
            let pids = std::fs::read_to_string(self.home.join("pids")).unwrap_or_default();
            pids.lines().map(str::to_owned).collect()
        }

        fn running(&self) -> Vec<String> {
            let alive = |pid: &String| {
                let probe = Command::new("kill")
                    .args(["-0", pid])
                    .stderr(Stdio::null())
                    .status();
                probe.unwrap().success()
            };
            self.started().into_iter().filter(alive).collect()
        }

        fn sessions(&self) -> usize {
            std::fs::read_dir(self.home.join(".acc/s")).map_or(0, Iterator::count)
        }
    }

    impl Drop for Env {
        fn drop(&mut self) {
            for pid in self.running() {
                let _ = Command::new("kill").arg(pid).status();
            }
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    /// Writes `input`, ends stdin and waits.
    fn finish(mut child: Child, input: &str) -> Output {
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    }

    fn turns_completed(out: &Output) -> usize {
        String::from_utf8_lossy(&out.stdout)
            .matches("turn_completed")
            .count()
    }

    #[test]
    fn input_during_a_turn_loses_no_events() {
        let env = Env::new("race");
        let record = env.home.join("record");
        let mut child = env
            .launch(&["--record", record.to_str().unwrap()])
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(b"hi\n").unwrap();
        // Blank lines do nothing but wake the loop, all through the turn.
        for _ in 0..1500 {
            if stdin.write_all(b"\n").is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(stdin);
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(turns_completed(&out), 1, "{out:?}");
        // Everything the session reported was printed.
        let events = std::fs::read_to_string(record.join("events.ndjson")).unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), events);
    }

    #[test]
    fn a_prompt_to_an_attached_session_runs_to_its_end() {
        let env = Env::new("attach");
        let first = finish(env.launch(&["--id", "s1", "--detach"]).spawn().unwrap(), "hi\n");
        assert_eq!(turns_completed(&first), 1, "{first:?}");
        assert_eq!(env.running().len(), 1);

        let second = finish(env.run(&["--attach", "s1"]).spawn().unwrap(), "again\n");
        assert!(second.status.success(), "{second:?}");
        // The replayed turn and the new one.
        assert_eq!(turns_completed(&second), 2, "{second:?}");
    }

    #[test]
    fn attaching_with_no_input_ends() {
        let env = Env::new("attach-eof");
        finish(env.launch(&["--id", "s1", "--detach"]).spawn().unwrap(), "hi\n");
        let out = finish(env.run(&["--attach", "s1", "--detach"]).spawn().unwrap(), "");
        assert!(out.status.success(), "{out:?}");
        assert_eq!(turns_completed(&out), 1, "{out:?}");
    }

    #[test]
    fn a_fork_does_not_outlive_the_run() {
        for (name, args, sessions) in [("fork", &[][..], 0), ("fork-keep", &["--keep"][..], 2)] {
            let env = Env::new(name);
            let mut child = env.launch(args).spawn().unwrap();
            let mut stdin = child.stdin.take().unwrap();
            stdin.write_all(b"hi\n").unwrap();
            let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
            assert!(lines.any(|l| l.unwrap().contains("turn_completed")));
            stdin.write_all(b":fork\nhi\n").unwrap();
            drop(stdin);
            assert!(lines.any(|l| l.unwrap().contains("turn_completed")));
            lines.for_each(drop);
            assert!(child.wait().unwrap().success());
            assert_eq!(env.started().len(), 2, "{name}: the fork is a process of its own");
            assert_eq!(env.running(), Vec::<String>::new(), "{name}");
            assert_eq!(env.sessions(), sessions, "{name}");
        }
    }

    #[test]
    fn a_failed_snapshot_write_still_stops_the_harness() {
        let env = Env::new("snapshot");
        let out = finish(
            env.launch(&["--snapshot-out", "/nonexistent/snapshot.json"])
                .spawn()
                .unwrap(),
            "hi\n",
        );
        assert!(!out.status.success(), "{out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("write snapshot"),
            "{out:?}"
        );
        assert_eq!(env.started().len(), 1);
        assert_eq!(env.running(), Vec::<String>::new());
        assert_eq!(env.sessions(), 0);
    }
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
    let status = acc().args(["race", "status", dir_str, "--json"]).output().unwrap();
    assert!(status.status.success(), "{status:?}");
    let status_txt = String::from_utf8_lossy(&status.stdout);
    assert!(!status_txt.contains("claude-opus"), "leaked id: {status_txt}");
    assert!(!status_txt.contains("gpt-6.3-astra"), "leaked model: {status_txt}");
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
    let rev = acc().args(["race", "reveal", dir_str, "--json"]).output().unwrap();
    assert!(rev.status.success(), "{rev:?}");
    let rev_json: serde_json::Value = serde_json::from_slice(&rev.stdout).unwrap();
    assert_eq!(rev_json["candidates"].as_array().unwrap().len(), 2);

    let _ = std::fs::remove_dir_all(&dir);
}
