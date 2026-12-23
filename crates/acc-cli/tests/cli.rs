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

/// A stand-in for Claude Code: reports `idle` on `initialize`, and like the real one
/// sends `system/init` only once the first prompt arrives. A prompt containing
/// `Reply with exactly: WORD` is answered with that word, others with `pong`.
#[cfg(unix)]
const FAKE_CLAUDE: &str = r#"#!/bin/sh
sid=5f3c1a52-8a3e-4c1e-9d47-2b6f0e9a7c11
started=
while IFS= read -r line; do
  case "$line" in
    *'"control_request"'*)
      id=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
      printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"commands":[],"models":[],"session_state":"idle"}}}\n' "$id"
      ;;
    *'"type":"user"'*)
      if [ -z "$started" ]; then
        started=1
        printf '{"type":"system","subtype":"init","session_id":"%s","tools":[],"mcp_servers":[],"model":"fake","permissionMode":"default","slash_commands":[]}\n' "$sid"
      fi
      word=$(printf '%s\n' "$line" | sed -n 's/.*Reply with exactly: \([A-Z_]*\).*/\1/p')
      printf '{"type":"assistant","message":{"id":"m1","type":"message","role":"assistant","model":"fake","content":[{"type":"text","text":"%s"}]},"session_id":"%s","parent_tool_use_id":null}\n' "${word:-pong}" "$sid"
      printf '{"type":"result","subtype":"success","is_error":false,"result":"%s","session_id":"%s","total_cost_usd":0,"usage":{"input_tokens":3,"output_tokens":4}}\n' "${word:-pong}" "$sid"
      ;;
  esac
done
"#;

/// A scratch directory with its own `$HOME`, removed on drop.
#[cfg(unix)]
struct Sandbox {
    base: std::path::PathBuf,
}

#[cfg(unix)]
impl Sandbox {
    fn new(name: &str) -> Self {
        let base = std::env::temp_dir().join(format!("acc-cli-{name}-{}", std::process::id()));
        std::fs::create_dir_all(base.join("home")).unwrap();
        Self { base }
    }

    fn path(&self, name: &str) -> String {
        self.base.join(name).to_str().unwrap().to_owned()
    }

    fn fake_claude(&self) -> String {
        use std::os::unix::fs::PermissionsExt as _;
        let path = self.path("fake-claude");
        std::fs::write(&path, FAKE_CLAUDE).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn acc(&self, args: &[&str]) -> std::process::Output {
        acc()
            .env("HOME", self.base.join("home"))
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    /// Runs `acc` and returns its stdout, failing the test if it failed.
    fn ok(&self, args: &[&str]) -> String {
        let out = self.acc(args);
        assert!(out.status.success(), "args={args:?}\n{out:?}");
        String::from_utf8(out.stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> serde_json::Value {
        serde_json::from_str(&self.ok(args)).unwrap()
    }

    /// Runs `acc` expecting its usage/host error exit, and returns stderr.
    fn err(&self, args: &[&str]) -> String {
        let out = self.acc(args);
        assert_eq!(out.status.code(), Some(2), "args={args:?}\n{out:?}");
        String::from_utf8(out.stderr).unwrap()
    }
}

#[cfg(unix)]
impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.base);
    }
}

#[cfg(unix)]
#[test]
fn harness_scenarios_start_claude_before_it_reports_a_session() {
    let sb = Sandbox::new("scenario");
    let program = format!("claude={}", sb.fake_claude());
    let report = sb.json(&[
        "test",
        "claude",
        "--suite",
        "prompt,attach_replay_snapshot",
        "--program",
        &program,
        "--timeout",
        "20",
        "--record-dir",
        &sb.path("rec"),
        "--json",
    ]);
    assert_eq!(report["passed"], 2, "{report}");
    assert_eq!(report["failed"], 0, "{report}");
    // Recordings of passing scenarios are dropped without --record-always.
    assert!(!sb.base.join("rec/claude/prompt").exists());
}

#[cfg(unix)]
#[test]
fn run_records_keeps_and_removes_a_local_session() {
    let sb = Sandbox::new("run");
    let (claude, rec, cwd) = (sb.fake_claude(), sb.path("rec"), sb.path(""));
    let events = sb.ok(&[
        "run",
        "claude",
        &cwd,
        "--id",
        "kept",
        "--program",
        &claude,
        "--prompt",
        "hi",
        "--record",
        &rec,
        "--timeout",
        "20",
        "--json",
    ]);
    assert!(events.lines().count() > 0);
    for line in events.lines() {
        serde_json::from_str::<serde_json::Value>(line).expect("one event per line");
    }
    let wire = |name: &str| std::fs::read_to_string(sb.base.join("rec").join(name)).unwrap();
    assert!(wire("in.ndjson").contains("\"initialize\""));
    assert!(wire("out.ndjson").contains("\"result\""));
    assert!(wire("transcript.json").contains("pong"));

    // An explicit --id keeps the stopped session for later inspection.
    let listed = sb.json(&["sessions", "list", "--json"]);
    assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed[0]["id"], "kept");
    assert!(sb.ok(&["sessions", "logs", "kept"]).contains("pong"));
    let items = sb.json(&["sessions", "transcript", "kept", "--json"]);
    assert!(
        items.as_array().unwrap().iter().any(|i| i["text"] == "pong"),
        "{items}"
    );
    let usage = sb.json(&["usage", "--session", "kept", "--json"]);
    assert_eq!(usage["total"]["output_tokens"], 4, "{usage}");

    assert!(sb.ok(&["sessions", "remove", "kept"]).contains("removed kept"));
    assert_eq!(sb.json(&["sessions", "list", "--json"]), serde_json::json!([]));

    // Without an id the session directory goes away with the run.
    sb.ok(&[
        "run",
        "claude",
        &cwd,
        "--program",
        &claude,
        "--prompt",
        "hi",
        "--timeout",
        "20",
    ]);
    assert_eq!(sb.json(&["sessions", "list", "--json"]), serde_json::json!([]));
}

#[cfg(unix)]
#[test]
fn prune_leaves_running_sessions_alone() {
    let sb = Sandbox::new("prune");
    let (claude, cwd) = (sb.fake_claude(), sb.path(""));
    for (id, extra) in [("done", None), ("live", Some("--detach"))] {
        let mut args = vec![
            "run",
            "claude",
            &cwd,
            "--id",
            id,
            "--program",
            &claude,
            "--prompt",
            "hi",
            "--timeout",
            "20",
        ];
        args.extend(extra);
        sb.ok(&args);
    }
    // Stopping is asynchronous; make sure the first one is gone.
    sb.ok(&["sessions", "kill", "done"]);
    let pruned = sb.ok(&["sessions", "prune"]);
    let listed = sb.json(&["sessions", "list", "--json"]);
    sb.ok(&["sessions", "remove", "live"]);
    assert_eq!(pruned.trim(), "removed done");
    assert_eq!(listed.as_array().unwrap().len(), 1, "{listed}");
    assert_eq!(listed[0]["id"], "live");
    assert_eq!(sb.ok(&["sessions", "prune"]).trim(), "nothing to prune");
}

#[cfg(unix)]
#[test]
fn worktree_changes_merge_back_or_report_a_conflict() {
    let sb = Sandbox::new("worktree");
    let repo = sb.path("repo");
    let git = |dir: &str, args: &[&str]| {
        let out = Command::new("git")
            .env("HOME", sb.base.join("home"))
            .args(["-C", dir])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
    };
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["config", "user.email", "t@localhost"]);
    std::fs::write(format!("{repo}/f"), "base\n").unwrap();
    git(&repo, &["add", "f"]);
    git(&repo, &["commit", "-qm", "base"]);

    let add = |name: &str| {
        let wt = sb.json(&["worktree", "add", &repo, name, "--json"]);
        assert_eq!(wt["branch"], format!("acc/{name}"));
        wt["dir"].as_str().unwrap().to_owned()
    };
    let (one, two) = (add("one"), add("two"));
    std::fs::write(format!("{one}/f"), "one\n").unwrap();
    std::fs::write(format!("{two}/f"), "two\n").unwrap();

    let diff = sb.json(&["worktree", "diff", "one", "--json"]);
    assert_eq!(diff.as_array().unwrap().len(), 1, "{diff}");
    assert_eq!(diff[0]["path"], "f");

    sb.ok(&["worktree", "merge", "one", "-m", "one"]);
    let merged = || std::fs::read_to_string(format!("{repo}/f")).unwrap();
    assert_eq!(merged(), "one\n");
    let err = sb.err(&["worktree", "merge", "two", "-m", "two"]);
    assert!(err.contains("merge conflict"), "{err}");
    assert_eq!(merged(), "one\n");

    sb.ok(&["worktree", "discard", "two"]);
    assert!(!std::path::Path::new(&two).exists());
    assert!(
        sb.err(&["worktree", "add", &repo, "../x"])
            .contains("invalid worktree name")
    );
}

#[cfg(unix)]
#[test]
fn mcp_commands_change_what_list_reports() {
    let sb = Sandbox::new("mcp");
    let proj = sb.path("proj");
    std::fs::create_dir_all(&proj).unwrap();
    fn scoped<'a>(proj: &'a str, args: &[&'a str]) -> Vec<&'a str> {
        [&["mcp"], args, &["--project", proj]].concat()
    }
    let list = || sb.json(&scoped(&proj, &["list", "--json"]));

    sb.ok(&scoped(
        &proj,
        &[
            "upsert",
            "claude",
            "--name",
            "srv",
            "--command",
            "echo",
            "--arg",
            "hi",
            "--env",
            "K=a=b",
        ],
    ));
    sb.ok(&scoped(&proj, &["copy", "claude", "pi", "srv"]));
    sb.ok(&scoped(&proj, &["disable", "pi", "srv"]));
    let listed = list();
    assert_eq!(listed["claude"][0]["name"], "srv", "{listed}");
    assert_eq!(listed["claude"][0]["enabled"], true, "{listed}");
    assert_eq!(listed["pi"][0]["enabled"], false, "{listed}");
    assert_eq!(
        listed["pi"][0]["transport"], listed["claude"][0]["transport"],
        "{listed}"
    );

    sb.ok(&scoped(&proj, &["remove", "claude", "srv"]));
    let listed = list();
    assert_eq!(listed["claude"], serde_json::json!([]));
    assert_eq!(listed["pi"][0]["name"], "srv");

    let missing = sb.err(&scoped(&proj, &["copy", "claude", "pi", "srv"]));
    assert!(missing.contains("not found in claude"), "{missing}");
    let both = sb.err(&scoped(
        &proj,
        &[
            "upsert",
            "claude",
            "--name",
            "x",
            "--command",
            "a",
            "--url",
            "http://b",
        ],
    ));
    assert!(both.contains("not both"), "{both}");
}

#[cfg(unix)]
#[test]
fn rejects_conflicting_arguments_before_touching_the_host() {
    let sb = Sandbox::new("args");
    for (args, want) in [
        (&["run"][..], "missing <harness>"),
        (&["run", "--attach", "a", "--revive", "b"], "cannot pass both"),
        (&["run", "claude", "--snapshot", "x"], "requires --attach"),
        (&["acp", "claude"], "no native ACP server"),
        (
            &["watch", "start", "a", "--command", "x", "--webhook", "y"],
            "not both",
        ),
        (&["watch", "start", "../a"], "invalid session id"),
        (&["fan-in"], "at least one"),
        (&["fan-in", "--log", "a:b"], "invalid offset"),
    ] {
        let err = sb.err(args);
        assert!(err.contains(want), "args={args:?}: {err}");
    }
    assert!(!sb.base.join("home/.acc").exists());
}

#[cfg(unix)]
#[test]
fn ssh_exec_passes_output_and_exit_code_through() {
    let out = acc()
        .args(["ssh", "exec", "echo out; echo err >&2; exit 7"])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(out.stdout, b"out\n");
    assert_eq!(out.stderr, b"err\n");
}
