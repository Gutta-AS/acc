#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;

use super::driver_setup::codex_permission_split;
use super::*;
use crate::command::Attachment;
use crate::harness::Launcher;
use crate::sandbox::Sandbox;

const CLAUDE_PERMISSION: &str = include_str!("../../tests/fixtures/claude/permission-deny.ndjson");
const CLAUDE_HI: &str = include_str!("../../tests/fixtures/claude/hi-and-controls.ndjson");
const CLAUDE_TASKS: &str = include_str!("../../tests/fixtures/claude/tasks-2.1.332.ndjson");
const CODEX_HANDSHAKE: &str = include_str!("../../tests/fixtures/codex/handshake.ndjson");
const PI_TURN: &str = include_str!("../../tests/fixtures/pi/rpc-turn-with-dialog.jsonl");
const CURSOR: &str = include_str!("../../tests/fixtures/acp/cursor-2026.10.01.out.ndjson");

fn req(h: Harness) -> LaunchRequest {
    LaunchRequest {
        harness: Some(h),
        cwd: "/w".into(),
        ..LaunchRequest::default()
    }
}

fn attached(h: Harness, log: &str, alive: bool) -> (Session, Vec<Update>) {
    let (s, _) = Session::launch(req(h), "s1", "first", 1).unwrap();
    let mut a = Session::attach(s.spec().clone(), "second").unwrap();
    let status = if alive {
        format!("alive 7 {}", log.len())
    } else {
        format!("exited 0 {}", log.len())
    };
    let mut ups = a.on_status(&status, 2);
    for chunk in log.as_bytes().chunks(611) {
        ups.extend(a.feed(chunk, 3));
    }
    (a, ups)
}

/// opencode 2.3.2: after `end_turn`, a finished background shell wakes
/// a turn nothing replies to; silence ends it, measured from the last
/// bytes fed and only once the replay has caught up.
#[test]
fn a_woken_turn_ends_on_tick_after_silence() {
    use crate::acp::WOKEN_TURN_QUIET_MS as QUIET;
    let log = include_str!("../../tests/fixtures/acp/opencode-2.3.2-background.out.ndjson");
    let (s, _) = Session::launch(req(Harness::Opencode), "s1", "first", 1).unwrap();
    let mut a = Session::attach(s.spec().clone(), "second").unwrap();
    let _ = a.on_status(&format!("alive 7 {}", log.len()), 2);
    let (head, tail) = log.split_at(log.len() / 2);
    a.feed(head.as_bytes(), 3);
    assert_eq!(a.next_tick_ms(), None, "still replaying");
    a.feed(tail.as_bytes(), 5);
    assert_eq!(
        a.state().map(|s| &s.state),
        Some(&RunState::Working { progress: None })
    );
    assert_eq!(a.next_tick_ms(), Some(5 + QUIET));
    assert!(a.tick(4 + QUIET).is_empty());
    let ups = a.tick(5 + QUIET);
    assert!(
        ups.iter().any(|u| matches!(u.event, Event::TurnCompleted)),
        "{ups:?}"
    );
    assert_eq!(a.state().map(|s| &s.state), Some(&RunState::Done));
    assert_eq!(a.next_tick_ms(), None);
    assert!(
        a.transcript()
            .items()
            .iter()
            .all(|i| i.status != crate::transcript::ItemStatus::Running)
    );
}

#[test]
fn codex_permission_splits_into_policy_or_profile() {
    assert_eq!(codex_permission_split(None), (None, None));
    assert_eq!(codex_permission_split(Some("  ")), (None, None));
    for p in ["untrusted", "on-request", "never"] {
        assert_eq!(codex_permission_split(Some(p)), (Some(p.into()), None));
    }
    assert_eq!(
        codex_permission_split(Some(" :workspace ")),
        (None, Some(":workspace".into()))
    );
}

#[test]
fn launches_inside_the_launcher_and_relaunches_keep_it() {
    let mut r = req(Harness::Claude);
    r.launcher = Some(Launcher {
        prefix: vec!["bwrap".into(), "--die-with-parent".into(), "--".into()],
        program: Some("/usr/bin/claude".into()),
        args: vec!["--dangerously-skip-permissions".into()],
    });
    let (mut s, exec) = Session::launch(r, "s1", "t", 1).unwrap();
    assert!(
        exec.script
            .contains("bwrap --die-with-parent -- /usr/bin/claude -p"),
        "{}",
        exec.script
    );
    assert!(exec.script.contains("--dangerously-skip-permissions"));
    let Ok(Outbound::Relaunch(again)) = s.command(Command::Fork) else {
        panic!("fork relaunches")
    };
    assert_eq!(again.launcher, s.spec().launcher);
}

#[test]
fn launch_writes_spec_and_queues_handshake_and_prompt() {
    let mut r = req(Harness::Claude);
    r.prompt = Some("hello".into());
    r.cwd = "~/proj".into();
    let (mut s, exec) = Session::launch(r, "c1", "ph", 5).unwrap();
    assert!(exec.script.contains("spec.json"));
    assert!(exec.script.contains("\"$HOME\"/proj"));
    let t = String::from_utf8(s.take_transmit()).unwrap();
    assert!(t.contains("\"ph-1\"") && t.contains("initialize"));
    assert!(t.contains("hello"));
    assert!(!s.is_replaying());
    let spec = SessionSpec::from_json(&s.spec().to_json()).unwrap();
    assert_eq!(spec.launch.program, "claude");
}

#[test]
fn system_prompt_maps_per_harness_and_survives_relaunch() {
    let with = |h: Harness| {
        let mut r = req(h);
        r.system_prompt = Some("Be brief.".into());
        Session::launch(r, "sp1", "t", 0).unwrap()
    };
    for h in [Harness::Claude, Harness::Pi] {
        let (s, _) = with(h);
        let args = &s.spec().launch.args;
        let i = args.iter().position(|a| a == "--append-system-prompt").unwrap();
        assert_eq!(args[i + 1], "Be brief.");
        assert_eq!(
            s.relaunch(false, None).system_prompt.as_deref(),
            Some("Be brief.")
        );
    }
    let (mut s, _) = with(Harness::Codex);
    let t = String::from_utf8(s.take_transmit()).unwrap();
    assert!(t.contains("\"developerInstructions\":\"Be brief.\""), "{t}");
    let (s, _) = with(Harness::Opencode);
    assert_eq!(s.spec().system_prompt.as_deref(), Some("Be brief."));
    let spec = SessionSpec::from_json(&s.spec().to_json()).unwrap();
    assert_eq!(spec.system_prompt.as_deref(), Some("Be brief."));
    // Blank means none.
    let mut r = req(Harness::Claude);
    r.system_prompt = Some("  ".into());
    let (s, _) = Session::launch(r, "sp2", "t", 0).unwrap();
    assert!(s.spec().system_prompt.is_none());
    assert!(!s.spec().launch.args.iter().any(|a| a == "--append-system-prompt"));
}

#[test]
fn ask_for_plan_joins_the_system_prompt_and_survives_relaunch() {
    use crate::progress::{ASK_FOR_PLAN, CLAUDE_TASK_TOOLS};
    let with = |h: Harness, prompt: Option<&str>| {
        let mut r = req(h);
        r.system_prompt = prompt.map(Into::into);
        r.ask_for_plan = true;
        Session::launch(r, "ap1", "t", 0).unwrap()
    };
    let (s, _) = with(Harness::Claude, Some("Be brief."));
    let args = &s.spec().launch.args;
    let i = args.iter().position(|a| a == "--append-system-prompt").unwrap();
    assert_eq!(args[i + 1], format!("Be brief.\n\n{ASK_FOR_PLAN}"));
    assert!(args.contains(&format!("--allowedTools={CLAUDE_TASK_TOOLS}")));
    assert!(s.relaunch(false, None).ask_for_plan);
    let spec = SessionSpec::from_json(&s.spec().to_json()).unwrap();
    assert!(spec.ask_for_plan);
    let spec = SessionSpec {
        native_id: Some("n".into()),
        ..spec
    };
    assert!(Session::revive(&spec, "t").is_ok_and(|(s, _)| s.spec().ask_for_plan));
    // pi has no to-do tool: its system prompt stays as given.
    let (s, _) = with(Harness::Pi, None);
    assert!(!s.spec().launch.args.iter().any(|a| a == "--append-system-prompt"));
    let (mut s, _) = with(Harness::Codex, None);
    let t = String::from_utf8(s.take_transmit()).unwrap();
    assert!(t.contains(ASK_FOR_PLAN), "{t}");
}

fn mcp_server() -> SessionMcpServer {
    SessionMcpServer {
        name: "acc_ui".into(),
        command: "sh".into(),
        args: vec!["/h/.acc-ui/server-1.sh".into()],
        env: BTreeMap::from([("ACC_UI_SESSION".into(), "s1".into())]),
        ..SessionMcpServer::default()
    }
}

#[test]
fn mcp_servers_map_per_harness_and_survive_relaunch() {
    let with = |h: Harness| {
        let mut r = req(h);
        r.mcp_servers = vec![mcp_server()];
        Session::launch(r, "mcp1", "t", 0)
    };
    let (s, exec) = with(Harness::Claude).unwrap();
    let arg = s
        .spec()
        .launch
        .args
        .iter()
        .find_map(|a| a.strip_prefix("--mcp-config="))
        .unwrap();
    assert_eq!(arg, "~/.acc/s/mcp1/mcp.json");
    let stdin = String::from_utf8(exec.stdin).unwrap();
    let config: serde_json::Value = serde_json::from_str(stdin.split_once('\n').unwrap().1).unwrap();
    assert_eq!(
        config,
        serde_json::json!({"mcpServers": {"acc_ui": {"command": "sh",
            "args": ["/h/.acc-ui/server-1.sh"], "env": {"ACC_UI_SESSION": "s1"}}}})
    );
    assert_eq!(s.relaunch(false, None).mcp_servers, [mcp_server()]);

    let (mut s, _) = with(Harness::Codex).unwrap();
    let t = String::from_utf8(s.take_transmit()).unwrap();
    let start = t
        .lines()
        .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .find(|v| v["method"] == "thread/start")
        .unwrap();
    assert_eq!(
        start["params"]["config"]["mcp_servers.acc_ui"],
        serde_json::json!({"command": "sh", "args": ["/h/.acc-ui/server-1.sh"], "env": {"ACC_UI_SESSION": "s1"}})
    );

    let (s, _) = with(Harness::Opencode).unwrap();
    let spec = SessionSpec::from_json(&s.spec().to_json()).unwrap();
    assert_eq!(spec.mcp_servers, [mcp_server()]);
    for to in [Harness::Pi, Harness::Claude] {
        assert_eq!(s.handoff(to, None).unwrap().mcp_servers, [mcp_server()]);
    }

    // pi loads ACC's extension, which registers them from the env.
    let (s, exec) = with(Harness::Pi).unwrap();
    let launch = &s.spec().launch;
    let e = launch.args.iter().position(|a| a == "-e").unwrap();
    assert_eq!(launch.args[e + 1], crate::detached::PI_MCP_EXTENSION);
    let (_, servers) = launch
        .env
        .iter()
        .find(|(k, _)| k == crate::detached::PI_MCP_ENV)
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(servers).unwrap(),
        serde_json::json!({"acc_ui": {"command": "sh",
            "args": ["/h/.acc-ui/server-1.sh"], "env": {"ACC_UI_SESSION": "s1"}}})
    );
    assert!(exec.script.contains("session-mcp.ts"), "{}", exec.script);
    assert_eq!(s.relaunch(false, None).mcp_servers, [mcp_server()]);
    for bad in ["", "a.b", "has space"] {
        let mut r = req(Harness::Claude);
        r.mcp_servers = vec![SessionMcpServer {
            name: bad.into(),
            ..mcp_server()
        }];
        assert!(matches!(
            Session::launch(r, "mcp2", "t", 0),
            Err(SessionError::InvalidMcpServer(_))
        ));
    }
    // Without servers nothing changes.
    let (s, _) = Session::launch(req(Harness::Claude), "mcp3", "t", 0).unwrap();
    assert!(!s.spec().launch.args.iter().any(|a| a.starts_with("--mcp-config")));
    assert!(!s.spec().to_json().contains("mcp_servers"));
    let (s, exec) = Session::launch(req(Harness::Pi), "mcp4", "t", 0).unwrap();
    assert!(!s.spec().launch.args.iter().any(|a| a == "-e"));
    assert!(
        s.spec()
            .launch
            .env
            .iter()
            .all(|(k, _)| k != crate::detached::PI_MCP_ENV)
    );
    assert!(!exec.script.contains("session-mcp.ts"));
}

fn http_server() -> SessionMcpServer {
    SessionMcpServer {
        name: "planui".into(),
        url: Some("https://planui.example/mcp".into()),
        headers: BTreeMap::from([("Authorization".into(), "Bearer s3cret-token".into())]),
        ..SessionMcpServer::default()
    }
}

#[test]
fn http_mcp_servers_take_either_shape_and_one_form_only() {
    let http: SessionMcpServer = serde_json::from_str(
        r#"{"name":"planui","url":"https://planui.example/mcp","headers":{"Authorization":"Bearer s3cret-token"}}"#,
    )
    .unwrap();
    assert_eq!(http, http_server());
    assert_eq!(
        serde_json::to_value(&http).unwrap(),
        serde_json::json!({"name": "planui", "url": "https://planui.example/mcp",
            "headers": {"Authorization": "Bearer s3cret-token"}})
    );
    let stdio: SessionMcpServer = serde_json::from_str(r#"{"name":"acc_ui","command":"sh"}"#).unwrap();
    assert_eq!(
        serde_json::to_value(&stdio).unwrap(),
        serde_json::json!({"name": "acc_ui", "command": "sh"})
    );
    assert_eq!(
        http.config(),
        serde_json::json!({"type": "http", "url": "https://planui.example/mcp",
            "headers": {"Authorization": "Bearer s3cret-token"}})
    );
    assert_eq!(
        http.codex_config(),
        serde_json::json!({"url": "https://planui.example/mcp",
            "http_headers": {"Authorization": "Bearer s3cret-token"}})
    );
    let launch = |server: SessionMcpServer| {
        let mut r = req(Harness::Claude);
        r.mcp_servers = vec![server];
        Session::launch(r, "mcp5", "t", 0).map(drop)
    };
    for bad in [
        // Both forms, neither, a URL that isn't HTTP, headers on stdio.
        SessionMcpServer {
            command: "sh".into(),
            ..http_server()
        },
        SessionMcpServer {
            name: "x".into(),
            ..SessionMcpServer::default()
        },
        SessionMcpServer {
            url: Some("file:///etc/passwd".into()),
            ..http_server()
        },
        SessionMcpServer {
            url: None,
            command: "sh".into(),
            ..http_server()
        },
    ] {
        assert!(
            matches!(launch(bad.clone()), Err(SessionError::InvalidMcpServer(_))),
            "{bad:?}"
        );
    }
    // pi can't take HTTP, so it fails the launch instead of dropping it.
    // ACP agents launch; their driver checks `mcpCapabilities.http`.
    for h in [
        Harness::Copilot,
        Harness::Cursor,
        Harness::Opencode,
        Harness::Antigravity,
    ] {
        let mut r = req(h);
        r.mcp_servers = vec![http_server()];
        assert!(Session::launch(r, "mcp6", "t", 0).is_ok(), "{h:?}");
    }
    let mut r = req(Harness::Pi);
    r.mcp_servers = vec![http_server()];
    assert!(matches!(
        Session::launch(r, "mcp6", "t", 0),
        Err(SessionError::Driver(DriverError::Unsupported { .. }))
    ));
    let mut r = req(Harness::Codex);
    r.mcp_servers = vec![http_server()];
    let (mut s, _) = Session::launch(r, "mcp7", "t", 0).unwrap();
    let t = String::from_utf8(s.take_transmit()).unwrap();
    assert!(t.contains(r#""mcp_servers.planui":{"http_headers""#), "{t}");
}

#[test]
fn claude_reads_mcp_servers_from_a_private_file_not_its_command_line() {
    let mut r = req(Harness::Claude);
    r.mcp_servers = vec![http_server(), mcp_server()];
    let (s, exec) = Session::launch(r, "mcpf", "t", 0).unwrap();
    let args = &s.spec().launch.args;
    assert!(
        args.contains(&"--mcp-config=~/.acc/s/mcpf/mcp.json".to_owned()),
        "{args:?}"
    );
    // No header or env value on the command line, in the script, or
    // anywhere but the launch's stdin.
    for secret in ["s3cret-token", "ACC_UI_SESSION"] {
        assert!(!args.iter().any(|a| a.contains(secret)), "{args:?}");
        assert!(!exec.script.contains(secret), "{}", exec.script);
    }
    let stdin = String::from_utf8(exec.stdin.clone()).unwrap();
    let (spec_line, config) = stdin.split_once('\n').unwrap();
    assert_eq!(SessionSpec::from_json(spec_line).as_ref(), Some(s.spec()));
    let config: serde_json::Value = serde_json::from_str(config).unwrap();
    assert_eq!(config["mcpServers"]["planui"]["type"], "http");
    assert_eq!(
        config["mcpServers"]["planui"]["headers"]["Authorization"],
        "Bearer s3cret-token"
    );
    assert!(
        exec.script
            .contains("--mcp-config=\"$HOME\"/.acc/s/mcpf/mcp.json")
    );
}

#[test]
fn mcp_secrets_in_spec_json_never_reach_a_script() {
    // Codex and ACP agents get no mcp.json, but spec.json still holds
    // the servers' headers and env; the launch and every later rewrite
    // of spec.json send it on stdin.
    for h in [Harness::Codex, Harness::Copilot, Harness::Claude] {
        let mut r = req(h);
        r.mcp_servers = vec![http_server(), mcp_server()];
        let (mut s, exec) = Session::launch(r, "mcps", "t", 0).unwrap();
        s.spec_dirty = true;
        let write = s.take_spec_write().unwrap();
        for secret in ["s3cret-token", "ACC_UI_SESSION"] {
            assert!(!exec.script.contains(secret), "{h:?}: {}", exec.script);
            assert!(!write.script.contains(secret), "{h:?}: {}", write.script);
        }
        let spec_line = String::from_utf8(exec.stdin).unwrap();
        let spec_line = spec_line.lines().next().unwrap();
        assert_eq!(
            SessionSpec::from_json(spec_line).as_ref(),
            Some(s.spec()),
            "{h:?}"
        );
        let written = String::from_utf8(write.stdin).unwrap();
        assert_eq!(
            SessionSpec::from_json(written.trim()).as_ref(),
            Some(s.spec()),
            "{h:?}"
        );
    }
}

#[test]
fn require_sandbox_needs_a_sandbox_and_is_kept() {
    let mut r = req(Harness::Claude);
    r.require_sandbox = true;
    assert!(matches!(
        Session::launch(r.clone(), "rs1", "t", 0),
        Err(SessionError::NoSandbox)
    ));
    r.sandbox = Some(Sandbox::default());
    let (s, exec) = Session::launch(r, "rs1", "t", 0).unwrap();
    assert!(s.spec().launch.sandbox.as_ref().unwrap().required);
    assert!(exec.script.contains("echo 7 >"), "{}", exec.script);
    let spec = SessionSpec::from_json(&s.spec().to_json()).unwrap();
    assert!(spec.require_sandbox);
    assert!(s.relaunch(false, None).require_sandbox);
    assert!(s.handoff(Harness::Codex, None).unwrap().require_sandbox);
    let (plain, _) = Session::launch(req(Harness::Claude), "rs2", "t", 0).unwrap();
    assert!(!plain.spec().to_json().contains("require_sandbox"));
}

#[test]
fn checkpoints_follow_the_session_and_precede_prompts() {
    let mut r = req(Harness::Claude);
    r.prompt = None;
    let (plain, exec) = Session::launch(r.clone(), "cp1", "t", 0).unwrap();
    assert!(!exec.script.contains("acc-checkpoints"));
    assert!(!plain.spec().to_json().contains("checkpoints"));
    assert!(!plain.remove_exec().script.contains("refs/acc/cp"));

    r.checkpoints = true;
    let (mut s, exec) = Session::launch(r, "cp1", "t", 0).unwrap();
    assert!(exec.script.contains("acc-checkpoints"));
    let spec = SessionSpec::from_json(&s.spec().to_json()).unwrap();
    assert!(spec.checkpoints);
    assert!(s.relaunch(true, None).checkpoints);
    assert!(s.handoff(Harness::Codex, None).unwrap().checkpoints);
    assert!(s.remove_exec().script.contains("refs/acc/cp"));

    // Only the write that carries the prompt takes one.
    let takes = |s: &Session| {
        s.input_exec(b"x".to_vec())
            .script
            .contains("acc_mark start input")
    };
    assert!(!takes(&s), "the handshake");
    s.command(Command::Prompt {
        text: "go".into(),
        attachments: Vec::new(),
        synthetic: false,
    })
    .unwrap();
    assert!(takes(&s));
    assert!(!takes(&s));
    s.command(Command::Interrupt).unwrap();
    assert!(!takes(&s));
}

#[test]
fn items_know_where_in_the_log_they_began() {
    // One big chunk, as a replay is fed: every item still has its line.
    let (a, _) = attached(Harness::Claude, CLAUDE_HI, false);
    let items = a.transcript().items();
    assert!(!items.is_empty());
    for i in items {
        let end = i.log_offset.expect("from the log") as usize;
        assert_eq!(CLAUDE_HI.as_bytes()[end - 1], b'\n', "{}", i.id);
    }
    assert!(items.windows(2).all(|w| w[0].log_offset <= w[1].log_offset));
    let snap = a.snapshot().unwrap();
    let b = Session::restore(&snap, a.spec().clone()).unwrap();
    assert_eq!(b.transcript().items(), items);
}

#[test]
fn spend_cap_becomes_the_harness_flag_in_its_own_unit() {
    let cap = |amount, unit| Some(SpendCap { amount, unit });
    let with = |h: Harness, c| {
        let mut r = req(h);
        r.spend_cap = c;
        Session::launch(r, "cap1", "t", 0)
    };
    let (s, _) = with(Harness::Claude, cap(2.5, SpendUnit::Usd)).unwrap();
    assert!(s.spec().launch.args.contains(&"--max-budget-usd=2.5".to_owned()));
    assert_eq!(s.relaunch(false, None).spend_cap, cap(2.5, SpendUnit::Usd));
    let (s, _) = with(Harness::Copilot, cap(100.0, SpendUnit::Credits)).unwrap();
    assert!(s.spec().launch.args.contains(&"--max-ai-credits=100".to_owned()));
    let spec = SessionSpec::from_json(&s.spec().to_json()).unwrap();
    assert_eq!(spec.spend_cap, cap(100.0, SpendUnit::Credits));
    // No other harness counts in Copilot's credits: a handoff leaves it behind.
    assert_eq!(s.handoff(Harness::Claude, None).unwrap().spend_cap, None);

    // Wrong unit, or a harness without a cap, doesn't launch.
    for (h, c) in [
        (Harness::Claude, cap(1.0, SpendUnit::Credits)),
        (Harness::Copilot, cap(1.0, SpendUnit::Usd)),
        (Harness::Codex, cap(1.0, SpendUnit::Usd)),
        (Harness::Pi, cap(1.0, SpendUnit::Usd)),
    ] {
        assert!(matches!(
            with(h, c),
            Err(SessionError::Driver(DriverError::Unsupported { .. }))
        ));
    }
    for bad in [0.0, -1.0, f64::NAN, f64::INFINITY] {
        assert!(matches!(
            with(Harness::Claude, cap(bad, SpendUnit::Usd)),
            Err(SessionError::InvalidSpendCap)
        ));
    }
    // Without a cap nothing changes.
    let (s, _) = with(Harness::Claude, None).unwrap();
    assert!(!s.spec().launch.args.iter().any(|a| a.starts_with("--max-")));
    assert!(!s.spec().to_json().contains("spend_cap"));
}

#[test]
fn mcp_server_names_are_checked_at_their_bounds_and_need_a_command() {
    let launch = |name: String, command: &str| {
        let mut r = req(Harness::Claude);
        r.mcp_servers = vec![SessionMcpServer {
            name,
            command: command.into(),
            ..mcp_server()
        }];
        Session::launch(r, "mcp4", "t", 0)
    };
    assert!(launch("a".into(), "sh").is_ok());
    assert!(launch("A-z_09".into(), "sh").is_ok());
    assert!(launch("x".repeat(64), "sh").is_ok());
    for (name, command) in [
        ("x".repeat(65), "sh"),
        ("é".into(), "sh"),
        ("ok".into(), ""),
        ("ok".into(), "  "),
    ] {
        assert!(
            matches!(launch(name.clone(), command), Err(SessionError::InvalidMcpServer(n)) if n == name),
            "{name:?} {command:?}"
        );
    }
}

#[test]
fn acp_needs_absolute_cwd_and_codex_waits_for_thread_to_prompt() {
    let mut r = req(Harness::Opencode);
    r.cwd = "proj".into();
    assert!(matches!(
        Session::launch(r, "o1", "t", 0),
        Err(SessionError::RelativeCwd(..))
    ));

    let mut r = req(Harness::Codex);
    r.prompt = Some("go".into());
    let (mut s, _) = Session::launch(r, "x1", "t", 0).unwrap();
    assert!(
        !String::from_utf8(s.take_transmit())
            .unwrap()
            .contains("turn/start")
    );
    s.feed(CODEX_HANDSHAKE.as_bytes(), 1);
    let t = String::from_utf8(s.take_transmit()).unwrap();
    assert!(t.contains("turn/start") && t.contains("\"go\""));
}

#[test]
fn launch_sends_images_with_or_without_text() {
    let png = Attachment::from_bytes("image/png", b"PNG");
    let mut r = req(Harness::Claude);
    r.attachments = vec![png.clone()];
    let (mut s, _) = Session::launch(r, "c2", "ph", 5).unwrap();
    let t = String::from_utf8(s.take_transmit()).unwrap();
    assert!(t.contains("\"type\":\"image\"") && t.contains("UE5H"));

    // Codex holds the whole prompt, images included, until it has a thread.
    let mut r = req(Harness::Codex);
    r.prompt = Some("go".into());
    r.attachments = vec![png];
    let (mut s, _) = Session::launch(r, "x2", "t", 0).unwrap();
    assert!(!String::from_utf8(s.take_transmit()).unwrap().contains("image"));
    s.feed(CODEX_HANDSHAKE.as_bytes(), 1);
    let t = String::from_utf8(s.take_transmit()).unwrap();
    assert!(t.contains("turn/start") && t.contains("data:image/png;base64,UE5H"));
}

#[test]
fn replay_never_transmits_and_resolves_answered_permissions() {
    let (mut a, ups) = attached(Harness::Claude, CLAUDE_PERMISSION, true);
    assert!(ups.iter().all(|u| u.replay));
    assert!(a.permissions().is_empty());
    assert!(!a.is_replaying());
    assert_eq!(a.offset(), CLAUDE_PERMISSION.len() as u64);
    // Only the attach queries go out, tagged as this client's.
    let t = String::from_utf8(a.take_transmit()).unwrap();
    assert!(t.contains("second-") && !t.contains("initialize"));
    assert!(a.transcript().len() >= 2);
}

#[test]
fn live_bytes_after_replay_are_not_replay() {
    let (s, _) = Session::launch(req(Harness::Claude), "s1", "a", 1).unwrap();
    let mut b = Session::attach(s.spec().clone(), "b").unwrap();
    let (head, tail) = CLAUDE_HI.split_at(CLAUDE_HI.len() / 2);
    let cut = head.rfind('\n').unwrap() + 1;
    let (head, tail) = (&CLAUDE_HI[..cut], format!("{}{tail}", &head[cut..]));
    b.on_status(&format!("alive 1 {}", head.len()), 0);
    let replayed = b.feed(head.as_bytes(), 0);
    let live = b.feed(tail.as_bytes(), 0);
    assert!(replayed.iter().all(|u| u.replay));
    assert!(live.iter().all(|u| !u.replay));
    assert!(live.iter().any(|u| u.event == Event::TurnCompleted));
}

#[test]
fn exited_session_closes_items_and_permissions() {
    let log: String = CLAUDE_PERMISSION
        .lines()
        .take_while(|l| !l.contains("\"tool_result\""))
        .map(|l| format!("{l}\n"))
        .collect();
    let (s, _) = Session::launch(req(Harness::Claude), "s1", "a", 1).unwrap();
    let mut b = Session::attach(s.spec().clone(), "b").unwrap();
    b.on_status(&format!("alive 1 {}", log.len()), 0);
    b.feed(log.as_bytes(), 0);
    assert_eq!(b.permissions().len(), 1);
    let ups = b.on_exit_file("0\n", 9);
    assert!(
        ups.iter()
            .any(|u| matches!(u.event, Event::Exited { code: Some(0) }))
    );
    assert!(b.permissions().is_empty());
    assert_eq!(b.state().map(|s| &s.state), Some(&RunState::Exited));
    assert!(!b.is_alive());
    assert!(b.take_transmit().is_empty() || !b.is_alive());
}

#[test]
fn stopped_by_signal_is_exited_and_failure_is_error() {
    let (s, _) = Session::launch(req(Harness::Pi), "p1", "a", 1).unwrap();
    let mut a = Session::attach(s.spec().clone(), "b").unwrap();
    a.on_exit_file("143\n", 2);
    assert_eq!(a.state().map(|s| &s.state), Some(&RunState::Exited));
    let mut b = Session::attach(s.spec().clone(), "c").unwrap();
    b.on_exit_file("1\n", 2);
    assert_eq!(b.state().map(|s| &s.state), Some(&RunState::Error));
}

#[test]
fn claude_exit_1_after_a_result_is_error_with_the_stderr_line() {
    // `claude -p` can exit 1 after a clean `result` (a deferred tool call
    // whose MCP server is gone, refused actions, a lost transcript).
    let result = CLAUDE_HI.lines().position(|l| l.contains("\"type\":\"result\""));
    let result = result.expect("the fixture ends a turn with a result");
    let log: String = CLAUDE_HI
        .lines()
        .take(result + 1)
        .map(|l| format!("{l}\n"))
        .collect();
    let (s, _) = Session::launch(req(Harness::Claude), "s1", "first", 1).unwrap();
    let mut a = Session::attach(s.spec().clone(), "second").unwrap();
    let status = format!("exited 1 {}\nE Error: MCP server missing\n", log.len());
    a.on_status(&status, 2);
    a.feed(log.as_bytes(), 3);
    let state = a.state().expect("a state");
    assert_eq!(state.state, RunState::Error);
    assert_eq!(
        state.message.as_deref(),
        Some("Exited with code 1: Error: MCP server missing")
    );

    // Live: the result arrives first (Done), then the process exits 1.
    let (s, _) = Session::launch(req(Harness::Claude), "s2", "first", 1).unwrap();
    let mut b = Session::attach(s.spec().clone(), "third").unwrap();
    b.on_status(&format!("alive 7 {}", log.len()), 2);
    b.feed(log.as_bytes(), 3);
    assert_eq!(b.state().map(|s| &s.state), Some(&RunState::Done));
    b.on_status(
        &format!("exited 1 {}\nE Error: MCP server missing\n", log.len()),
        4,
    );
    let state = b.state().expect("a state");
    assert_eq!(state.state, RunState::Error);
    assert_eq!(
        state.message.as_deref(),
        Some("Exited with code 1: Error: MCP server missing")
    );
}

#[test]
fn exit_known_before_replay_stays_exited() {
    let (a, _) = attached(Harness::Claude, CLAUDE_HI, false);
    assert_eq!(a.state().map(|s| &s.state), Some(&RunState::Exited));
}

#[test]
fn copilot_status_reads_the_prompts_its_log_lacks() {
    let (s, _) = Session::launch(req(Harness::Copilot), "s1", "first", 1).unwrap();
    let mut spec = s.spec().clone();
    let a = Session::attach(spec.clone(), "second").unwrap();
    assert!(!a.status_exec().script.contains(HISTORY_MARK), "no native id yet");

    spec.native_id = Some("c0ffee".into());
    let mut a = Session::attach(spec, "second").unwrap();
    assert!(
        a.status_exec()
            .script
            .contains("session-state/c0ffee/events.jsonl")
    );
    let log = concat!(
        r#"{"jsonrpc":"2.0","id":"first-1","result":{"sessionId":"c0ffee"}}"#,
        "\n",
        r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"c0ffee","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ok"}}}}"#,
        "\n",
    );
    let status = format!(
        "alive 7 {}\n{HISTORY_MARK}\n{}\n",
        log.len(),
        r#"{"type":"user.message","data":{"content":"say ok"}}"#
    );
    a.on_status(&status, 2);
    assert!(a.is_alive());
    a.feed(log.as_bytes(), 3);
    let items: Vec<_> = a
        .transcript()
        .items()
        .iter()
        .map(|i| (i.kind, i.text.as_str()))
        .collect();
    assert_eq!(
        items,
        [(ItemKind::UserMessage, "say ok"), (ItemKind::AgentMessage, "ok")]
    );
}

#[test]
fn dead_session_replays_without_queries() {
    let (mut a, _) = attached(Harness::Pi, PI_TURN, false);
    assert!(a.take_transmit().is_empty());
    assert!(!a.transcript().is_empty());
}

#[test]
fn a_spec_records_the_session_id_model_and_title_once() {
    let mut spec = SessionSpec::new("s", Harness::Claude, "/tmp", Harness::Claude.launch(None), 0);
    let started = Event::SessionStarted {
        harness: Harness::Claude,
        native_id: "abc".into(),
        model: Some("m1".into()),
    };
    assert!(spec.record(&started));
    assert!(!spec.record(&started), "nothing new");
    assert_eq!(
        (spec.native_id.as_deref(), spec.model.as_deref()),
        (Some("abc"), Some("m1"))
    );
    // A chosen model is kept.
    let other = Event::SessionStarted {
        harness: Harness::Claude,
        native_id: "abc".into(),
        model: Some("m2".into()),
    };
    assert!(!spec.record(&other));
    assert_eq!(spec.model.as_deref(), Some("m1"));
    let titled = Event::TitleChanged {
        title: "Fix it".into(),
    };
    assert!(spec.record(&titled));
    assert!(!spec.record(&titled));
    assert_eq!(spec.title.as_deref(), Some("Fix it"));
    assert!(!spec.record(&Event::TurnCompleted));
}

#[test]
fn claude_fork_is_a_relaunch_from_the_native_id() {
    let (mut a, _) = attached(Harness::Claude, CLAUDE_HI, true);
    let Ok(Outbound::Relaunch(r)) = a.command(Command::Fork) else {
        panic!("relaunch")
    };
    assert!(r.fork && !r.replaces_parent);
    assert_eq!(r.resume.as_deref(), Some("5f3c1a52-8a3e-4c1e-9d47-2b6f0e9a7c11"));
    assert_eq!(r.parent.as_deref(), Some("s1"));
}

#[test]
fn revive_needs_the_harness_session_id() {
    let (s, _) = Session::launch(req(Harness::Claude), "s1", "a", 1).unwrap();
    assert_eq!(
        Session::revive(s.spec(), "b").err(),
        Some(SessionError::NotResumable("s1".into()))
    );
}

#[test]
fn revive_resumes_the_same_session_after_the_earlier_runs_output() {
    let mut r = req(Harness::Claude);
    r.title = Some("Fix the build".into());
    r.permission = Some("acceptEdits".into());
    r.labels.insert("from".into(), "phone".into());
    r.launcher = Some(Launcher {
        prefix: vec!["nice".into()],
        program: None,
        args: vec![],
    });
    let (mut first, _) = Session::launch(r, "s1", "a", 1).unwrap();
    first.feed(CLAUDE_HI.as_bytes(), 2);
    let snapshot = first.snapshot().expect("snapshot");
    let spec = first.spec().clone();
    let native = spec.native_id.clone().expect("native id");

    let (mut s, exec) = Session::revive(&spec, "b").unwrap();
    assert_eq!(s.spec().id, "s1");
    assert_eq!(s.spec().created_ms, 1);
    assert_eq!(s.spec().native_id.as_deref(), Some(native.as_str()));
    assert_eq!(s.spec().title.as_deref(), Some("Fix the build"));
    assert_eq!(s.spec().labels, spec.labels);
    assert!(!s.spec().fork && s.spec().parent.is_none());
    assert!(exec.script.contains("nice claude"), "{}", exec.script);
    assert!(
        exec.script.contains(&format!("--resume {native}")),
        "{}",
        exec.script
    );
    assert!(exec.script.contains("acceptEdits"), "{}", exec.script);
    assert!(
        exec.script.contains("CLAUDE_CODE_DISABLE_DEFERRED_TOOL_RESUME"),
        "a revived session must not run a deferred tool call: {}",
        exec.script
    );

    s.on_launched(&format!("42\nL {}\n", CLAUDE_HI.len()));
    assert_eq!(
        s.offset(),
        CLAUDE_HI.len() as u64,
        "the earlier run's output is skipped"
    );
    s.feed(b"{\"type\":\"keep_alive\"}\n", 3);
    assert!(s.offset() > CLAUDE_HI.len() as u64);
    assert!(
        Session::restore(&snapshot, s.spec().clone()).is_ok(),
        "snapshots from before still match the session"
    );
}

#[test]
fn an_account_profile_runs_the_harness_under_its_directory() {
    let launch = |h: Harness, account: &str| {
        Session::launch(
            LaunchRequest {
                account: Some(account.into()),
                sandbox: Some(Sandbox::default()),
                ..req(h)
            },
            "s1",
            "a",
            1,
        )
    };
    let (s, exec) = launch(Harness::Claude, "work").unwrap();
    let dir = "~/.acc/a/claude-code/work".to_owned();
    assert!(
        s.spec()
            .launch
            .env
            .contains(&("CLAUDE_CONFIG_DIR".into(), dir.clone()))
    );
    assert!(s.spec().launch.sandbox.as_ref().unwrap().write.contains(&dir));
    assert!(
        exec.script
            .contains("CLAUDE_CONFIG_DIR=\"$HOME\"/.acc/a/claude-code/work")
    );
    assert_eq!(s.spec().account.as_deref(), Some("work"));
    assert!(matches!(
        launch(Harness::Claude, "../x"),
        Err(SessionError::InvalidAccount(_))
    ));
    assert!(matches!(
        launch(Harness::Antigravity, "work"),
        Err(SessionError::Driver(DriverError::Unsupported { .. }))
    ));

    // Revivals keep it.
    let mut spec = s.spec().clone();
    spec.native_id = Some("abc".into());
    let (again, _) = Session::revive(&spec, "b").unwrap();
    assert_eq!(again.spec().account.as_deref(), Some("work"));
    assert!(
        !again
            .spec()
            .launch
            .args
            .iter()
            .any(|a| a == "--allow-account-switch")
    );
}

#[test]
fn switching_accounts_resumes_or_primes() {
    let (mut s, _) = Session::launch(req(Harness::Claude), "s1", "a", 1).unwrap();
    s.spec.native_id = Some("abc".into());
    let Ok(Outbound::Relaunch(r)) = s.command(Command::SwitchAccount {
        account: Some("work".into()),
    }) else {
        panic!("relaunch")
    };
    assert_eq!(
        (r.account.as_deref(), r.resume.as_deref()),
        (Some("work"), Some("abc"))
    );
    assert!(r.replaces_parent && r.allow_account_switch);
    let (next, _) = Session::launch(r, "s2", "a", 2).unwrap();
    assert!(
        next.spec()
            .launch
            .args
            .iter()
            .any(|a| a == "--allow-account-switch")
    );
    // Back to the default login.
    let Ok(Outbound::Relaunch(r)) = s.command(Command::SwitchAccount { account: None }) else {
        panic!("relaunch")
    };
    assert_eq!(r.account, None);

    // ACP agents start over, primed with the conversation.
    let (mut s, _) = Session::launch(req(Harness::Copilot), "s3", "a", 1).unwrap();
    let Ok(Outbound::Relaunch(r)) = s.command(Command::SwitchAccount {
        account: Some("work".into()),
    }) else {
        panic!("relaunch")
    };
    assert_eq!(r.resume, None);
    assert!(r.prompt.is_some() && !r.allow_account_switch);

    let (mut s, _) = Session::launch(req(Harness::Antigravity), "s4", "a", 1).unwrap();
    assert!(s.command(Command::SwitchAccount { account: None }).is_err());
}

#[test]
fn revive_resumes_acp_in_protocol() {
    let (s, _) = Session::launch(req(Harness::Cursor), "s1", "a", 1).unwrap();
    let mut spec = s.spec().clone();
    spec.native_id = Some("abc".into());
    let (s, _) = Session::revive(&spec, "b").unwrap();
    assert_eq!(s.spec().resume.as_deref(), Some("abc"));
    assert_eq!(s.spec().launch, spec.launch, "no resume flag on the command line");
}

#[test]
fn spawn_flag_permissions_relaunch_with_the_new_value() {
    let mut r = req(Harness::Cursor);
    r.model = Some("m1".into());
    let (mut s, _) = Session::launch(r, "s1", "a", 1).unwrap();
    let Ok(Outbound::Relaunch(again)) = s.command(Command::SetOption {
        id: OptionId::Permission,
        value: "yolo".into(),
    }) else {
        panic!("Cursor: a spawn-flag permission relaunches")
    };
    assert_eq!(again.permission.as_deref(), Some("yolo"));
    assert_eq!(again.model.as_deref(), Some("m1"), "the model stays");
    assert!(again.replaces_parent && !again.fork);

    // Opencode's `auto` permission is handled live in AcpDriver (`Apply::Live`),
    // so toggling it does not require a relaunch.
    let (mut s, _) = Session::launch(req(Harness::Opencode), "s1", "a", 1).unwrap();
    let Ok(Outbound::Send(bytes)) = s.command(Command::SetOption {
        id: OptionId::Permission,
        value: "auto".into(),
    }) else {
        panic!("Opencode permission applies live without relaunch")
    };
    assert!(bytes.is_empty());
    assert_eq!(
        s.options()
            .iter()
            .find(|o| o.id == OptionId::Permission)
            .and_then(|o| o.current.as_deref()),
        Some("auto")
    );

    let (mut s, _) = Session::launch(req(Harness::Cursor), "s1", "a", 1).unwrap();
    let Ok(Outbound::Relaunch(again)) = s.command(Command::SetOption {
        id: OptionId::Model,
        value: "m2".into(),
    }) else {
        panic!("a Cursor model change relaunches")
    };
    assert_eq!(again.model.as_deref(), Some("m2"));
}

#[test]
fn a_revive_the_harness_has_lost_starts_afresh_with_the_conversation() {
    let (mut first, _) = Session::launch(req(Harness::Antigravity), "s1", "a", 1).unwrap();
    let mut spec = first.spec().clone();
    spec.native_id = Some("lost".into());
    // The conversation the earlier run had, as its client saw it.
    first.feed(
        br#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"lost","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done so far"}}}}"#,
        2,
    );
    first.feed(b"\n", 2);

    let (mut s, _) = Session::revive(&spec, "b").unwrap();
    s.on_launched("42\nL 0\n");
    let ids: Vec<Value> = String::from_utf8(s.take_transmit())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap()["id"].clone())
        .collect();
    let init = format!(
        r#"{{"jsonrpc":"2.0","id":{},"result":{{"protocolVersion":1,"agentCapabilities":{{"loadSession":true}}}}}}"#,
        ids[0]
    );
    s.feed(format!("{init}\n").as_bytes(), 3);
    let load: Value = serde_json::from_slice(&s.take_transmit()).unwrap();
    assert_eq!(load["method"], "session/load");
    assert_eq!(s.failure(), None);
    let gone = format!(
        r#"{{"jsonrpc":"2.0","id":{},"error":{{"code":-32002,"message":"Resource not found"}}}}"#,
        load["id"]
    );
    s.feed(format!("{gone}\n").as_bytes(), 4);
    assert_eq!(s.state().map(|st| st.state.clone()), Some(RunState::Error));
    assert_eq!(s.failure(), Some(DriverError::SessionNotFound("lost".into())));

    let r = first.fresh_start(Some("go on"));
    assert_eq!(r.harness, Some(Harness::Antigravity));
    assert!(r.resume.is_none() && !r.fork && r.replaces_parent);
    assert_eq!(r.parent.as_deref(), Some("s1"));
    assert_eq!(r.model, first.spec().model);
    let prompt = r.prompt.unwrap();
    assert!(prompt.contains("done so far"), "{prompt}");
    assert!(prompt.ends_with("go on"), "{prompt}");
}

#[test]
fn a_fresh_launch_follows_from_the_start() {
    let (mut s, _) = Session::launch(req(Harness::Claude), "s1", "a", 1).unwrap();
    s.on_launched("42\nL 0\n");
    assert_eq!(s.offset(), 0);
}

#[test]
fn native_id_and_title_mark_spec_for_rewrite_once() {
    let (mut s, _) = Session::launch(req(Harness::Claude), "s1", "a", 1).unwrap();
    s.feed(CLAUDE_HI.as_bytes(), 2);
    assert!(s.spec().native_id.is_some());
    let exec = s.take_spec_write().expect("spec write");
    assert!(exec.script.contains("spec.json"));
    assert!(s.take_spec_write().is_none());
}

#[test]
fn claude_names_fresh_untitled_sessions_only() {
    let asks = |r: LaunchRequest| {
        let (mut s, _) = Session::launch(r, "s1", "a", 1).unwrap();
        s.feed(CLAUDE_HI.as_bytes(), 2);
        String::from_utf8(s.take_transmit())
            .unwrap()
            .contains("generate_session_title")
    };
    let mut r = req(Harness::Claude);
    r.prompt = Some("fix the login test".into());
    assert!(asks(r.clone()));
    assert!(!asks(LaunchRequest {
        title: Some("mine".into()),
        ..r.clone()
    }));
    assert!(!asks(LaunchRequest {
        resume: Some("abc".into()),
        ..r
    }));
}

#[test]
fn the_harness_names_the_session() {
    let mut r = req(Harness::Cursor);
    r.title = Some("mine".into());
    let (mut s, _) = Session::launch(r, "s1", "a", 1).unwrap();
    s.feed(CURSOR.as_bytes(), 2);
    assert_eq!(s.spec().title.as_deref(), Some("Echo Live Test"));
    assert!(s.take_spec_write().is_some());
}

/// Reads the first half of `log` (at a line boundary), saves a
/// snapshot, restores it and reads the rest: the result must match a
/// client that read the whole log in one go.
fn restored_matches_full_read(h: Harness, log: &str) {
    let (full, _) = attached(h, log, true);
    let (s, _) = Session::launch(req(h), "s1", "first", 1).unwrap();
    let cut = log[..log.len() / 2].rfind('\n').map_or(0, |i| i + 1);
    let (head, tail) = log.split_at(cut);
    let mut a = Session::attach(s.spec().clone(), "second").unwrap();
    a.on_status(&format!("alive 7 {}", head.len()), 2);
    a.feed(head.as_bytes(), 3);
    let sent = a.take_transmit();
    let snap = a.snapshot().expect("snapshot");

    let mut b = Session::restore(&snap, s.spec().clone()).unwrap();
    assert_eq!(b.offset(), head.len() as u64);
    b.on_status(&format!("alive 7 {}", log.len()), 4);
    assert!(b.is_replaying() || tail.is_empty());
    let ups = b.feed(tail.as_bytes(), 5);
    assert!(ups.iter().all(|u| u.replay), "{h:?}: gained history is replay");
    assert!(!b.is_replaying());
    assert_eq!(b.transcript().items(), full.transcript().items(), "{h:?}");
    assert_eq!(b.usage(), full.usage(), "{h:?}");
    assert_eq!(b.progress(), full.progress(), "{h:?}");
    assert_eq!(b.commands(), full.commands(), "{h:?}");
    assert_eq!(b.options(), full.options(), "{h:?}");
    if !sent.is_empty() {
        assert!(b.take_transmit().is_empty(), "{h:?}: handshake sent once");
    }
}

#[test]
fn restored_snapshot_reads_on_like_a_full_replay() {
    restored_matches_full_read(Harness::Claude, CLAUDE_HI);
    restored_matches_full_read(Harness::Claude, CLAUDE_PERMISSION);
    restored_matches_full_read(Harness::Claude, CLAUDE_TASKS);
    restored_matches_full_read(Harness::Codex, CODEX_HANDSHAKE);
    restored_matches_full_read(Harness::Pi, PI_TURN);
    restored_matches_full_read(
        Harness::Opencode,
        include_str!("../../tests/fixtures/acp/opencode-1.18.35.out.ndjson"),
    );
}

#[test]
fn reattaching_doesnt_repeat_the_attach_queries() {
    let (mut a, _) = attached(Harness::Claude, CLAUDE_HI, true);
    assert!(!a.take_transmit().is_empty());
    a.on_status(&format!("alive 7 {}", CLAUDE_HI.len()), 9);
    assert!(a.take_transmit().is_empty());
    let mut b = Session::restore(&a.snapshot().unwrap(), a.spec().clone()).unwrap();
    b.on_status(&format!("alive 7 {}", CLAUDE_HI.len()), 10);
    assert!(!b.is_replaying());
    assert!(b.take_transmit().is_empty());
}

#[test]
fn a_shorter_log_than_the_snapshot_read_starts_over() {
    let (a, _) = attached(Harness::Claude, CLAUDE_HI, true);
    let mut b = Session::restore(&a.snapshot().unwrap(), a.spec().clone()).unwrap();
    b.on_status("alive 8 10", 2);
    assert_eq!(b.offset(), 0);
    assert!(b.transcript().is_empty());
    assert!(b.is_replaying());
    let ups = b.feed(&CLAUDE_HI.as_bytes()[..10], 3);
    assert!(ups.iter().all(|u| u.replay));
}

#[test]
fn snapshots_of_another_session_or_version_are_refused() {
    let (a, _) = attached(Harness::Claude, CLAUDE_HI, false);
    let snap = a.snapshot().unwrap();
    let mut other = a.spec().clone();
    other.id = "s2".into();
    assert!(matches!(
        Session::restore(&snap, other),
        Err(SessionError::Snapshot(_))
    ));
    let old = snap.replacen(&format!("\"v\":{SNAPSHOT_VERSION}"), "\"v\":0", 1);
    assert!(matches!(
        Session::restore(&old, a.spec().clone()),
        Err(SessionError::Snapshot(_))
    ));
    assert!(Session::restore("{", a.spec().clone()).is_err());
    // An exited session stays exited and keeps its title.
    let b = Session::restore(&snap, a.spec().clone()).unwrap();
    assert!(!b.is_alive());
    assert_eq!(b.state().map(|s| &s.state), Some(&RunState::Exited));
    assert_eq!(b.spec().title, a.spec().title);
}

#[test]
fn progress_follows_the_task_list_and_survives_a_restore() {
    use crate::progress::PlanCounts;
    let (a, _) = attached(Harness::Claude, CLAUDE_TASKS, true);
    let p = a.progress();
    assert_eq!(
        p.counts(),
        Some(PlanCounts {
            completed: 3,
            in_progress: 0,
            total: 3
        })
    );
    assert_eq!(p.percent(), Some(100));
    assert_eq!(p.current_step(), None);
    assert_eq!(p.activity.turns, 1);
    // ToolSearch, three creates and six updates.
    assert_eq!(p.activity.items_completed, 10);
    assert_eq!(p.activity.turn_started_ms, None);
    assert_eq!(p.activity.current, None);
    let b = Session::restore(&a.snapshot().unwrap(), a.spec().clone()).unwrap();
    assert_eq!(b.progress(), p);

    // Read live, the same events give the same plan and counts.
    let mut live = crate::live::Session::new(crate::live::SessionConfig::new(Harness::Claude, "/w"));
    live.receive(CLAUDE_TASKS.as_bytes(), 50);
    let l = live.progress();
    assert_eq!((&l.plan, &l.goal), (&p.plan, &p.goal));
    assert_eq!(
        (
            l.activity.turns,
            l.activity.items_completed,
            l.activity.items_failed
        ),
        (
            p.activity.turns,
            p.activity.items_completed,
            p.activity.items_failed
        )
    );
    assert_eq!(l.activity.last_activity_ms, Some(50));
}

#[test]
fn usage_record_adds_up_turns_and_survives_a_restore() {
    let log = include_str!("../../tests/fixtures/claude/background-agent-wakes.ndjson");
    let (a, _) = attached(Harness::Claude, log, true);
    let rec = a.usage_record();
    assert_eq!(rec.session_id, "s1");
    let spent: u64 = rec.buckets.iter().map(|b| b.spend.output_tokens).sum();
    assert_eq!(spent, 335 + 75);
    // Replayed history is dated to the session's start.
    assert!(rec.buckets.iter().all(|b| b.start_ms == 0));
    let b = Session::restore(&a.snapshot().unwrap(), a.spec().clone()).unwrap();
    assert_eq!(b.usage_record(), rec);
}

#[test]
fn worktree_sessions_keep_it_through_relaunches() {
    let mut r = req(Harness::Claude);
    r.worktree = Some("../x".into());
    assert!(matches!(
        Session::launch(r.clone(), "s1", "t", 1),
        Err(SessionError::InvalidWorktree(_))
    ));
    let (plain, _) = Session::launch(req(Harness::Claude), "s0", "t", 1).unwrap();
    assert_eq!(plain.worktree_diff_exec(), Err(SessionError::NoWorktree));
    assert_eq!(plain.checkpoint_list_exec(), Err(SessionError::NoCheckpoints));

    r.worktree = Some("s1".into());
    let (mut s, _) = Session::launch(r, "s1", "t", 1).unwrap();
    let spec = SessionSpec::from_json(&s.spec().to_json()).unwrap();
    assert_eq!(spec.worktree.as_deref(), Some("s1"));
    assert!(s.worktree_diff_exec().unwrap().script.contains(".acc/w/s1"));
    let merge = s.worktree_merge_exec("done", true).unwrap().script;
    assert!(merge.contains("--squash"));
    let discard = s.worktree_discard_exec().unwrap().script;
    assert!(discard.contains("kill -TERM") && discard.contains("worktree remove"));
    let Ok(Outbound::Relaunch(again)) = s.command(Command::Fork) else {
        panic!("fork relaunches")
    };
    assert_eq!(again.worktree.as_deref(), Some("s1"));
}

#[test]
fn sandboxed_sessions_keep_it_through_relaunches_and_handoffs() {
    let mut r = req(Harness::Claude);
    r.sandbox = Some(Sandbox::default());
    r.launcher = Some(Launcher {
        prefix: vec!["nice".into()],
        ..Launcher::default()
    });
    let (mut s, exec) = Session::launch(r, "s1", "t", 1).unwrap();
    assert!(exec.script.contains("bwrap") && exec.script.contains("sandbox-exec"));
    let spec = SessionSpec::from_json(&s.spec().to_json()).unwrap();
    let rules = spec.launch.sandbox.clone().unwrap();
    assert!(rules.write.iter().any(|p| p == "~/.claude"));
    assert_eq!(
        spec.launch.program, "nice",
        "the launcher runs inside the sandbox"
    );

    let Ok(Outbound::Relaunch(fork)) = s.command(Command::Fork) else {
        panic!("fork relaunches")
    };
    assert_eq!(fork.sandbox, Some(Sandbox::default()));

    let Ok(Outbound::Relaunch(h)) = s.command(Command::Handoff {
        harness: Harness::Codex,
        prompt: None,
    }) else {
        panic!("handoff relaunches")
    };
    assert_eq!(
        (h.sandbox.clone(), h.launcher.clone()),
        (Some(Sandbox::default()), s.spec().launcher.clone())
    );
    let (codex, _) = Session::launch(h, "s2", "t", 2).unwrap();
    let rules = codex.spec().launch.sandbox.clone().unwrap();
    assert!(
        rules.write.iter().any(|p| p == "~/.codex"),
        "re-resolved for Codex"
    );
    assert!(!rules.write.iter().any(|p| p == "~/.claude"));
}

#[test]
fn unconfined_sandbox_is_noticed_once() {
    let mut r = req(Harness::Pi);
    r.sandbox = Some(Sandbox::default());
    let (mut s, _) = Session::launch(r, "s1", "t", 1).unwrap();
    assert_eq!(s.sandbox(), None);
    let ups = s.on_launched("4242\nB none bwrap not found\n");
    assert!(
        matches!(&ups[..], [Update { event: Event::Notice { message }, .. }] if message.contains("bwrap not found"))
    );
    assert!(
        s.on_status("alive 4242 0\nB none bwrap not found\n", 2)
            .is_empty()
    );
    assert!(matches!(s.sandbox(), Some(Applied::None { .. })));

    let mut a = Session::attach(s.spec().clone(), "b").unwrap();
    let ups = a.on_status("alive 4242 0\nB none bwrap not found\n", 2);
    assert!(
        ups.iter().any(|u| matches!(&u.event, Event::Notice { .. })),
        "attaching clients see it"
    );
    let mut b = Session::attach(s.spec().clone(), "c").unwrap();
    assert!(b.on_status("alive 4242 0\nB bwrap\n", 2).is_empty());
    assert_eq!(b.sandbox(), Some(&Applied::Bwrap));
}

#[test]
fn handoff_relaunches_another_harness_primed_with_the_conversation() {
    let (mut a, _) = attached(Harness::Claude, CLAUDE_HI, true);
    let Ok(Outbound::Relaunch(r)) = a.command(Command::Handoff {
        harness: Harness::Codex,
        prompt: Some("carry on".into()),
    }) else {
        panic!("handoff relaunches")
    };
    assert_eq!(r.harness, Some(Harness::Codex));
    assert_eq!((r.cwd.as_str(), r.parent.as_deref()), ("/w", Some("s1")));
    assert!(r.resume.is_none() && !r.replaces_parent);
    let prompt = r.prompt.unwrap();
    assert!(
        prompt.starts_with("This conversation started in Claude Code"),
        "{prompt}"
    );
    assert!(prompt.contains("[assistant]\nhi"), "{prompt}");
    assert!(prompt.ends_with("carry on"));
    assert!(matches!(
        a.command(Command::Handoff {
            harness: Harness::Claude,
            prompt: None
        }),
        Err(SessionError::Driver(DriverError::Unsupported { .. }))
    ));
}

#[test]
fn policy_answers_waiting_and_new_approvals_but_never_history() {
    use crate::policy::{Decision, Rule};
    let open: String = CLAUDE_PERMISSION
        .lines()
        .take_while(|l| !l.contains("\"tool_result\""))
        .map(|l| format!("{l}\n"))
        .collect();
    let (s, _) = Session::launch(req(Harness::Claude), "s1", "a", 1).unwrap();
    let mut b = Session::attach(s.spec().clone(), "b").unwrap();
    b.on_status(&format!("alive 1 {}", open.len()), 0);
    let deny_all = Policy {
        rules: vec![Rule {
            decision: Decision::Deny,
            tool: None,
            path: None,
            command: None,
            read_only: false,
        }],
    };
    // Nothing is answered while replaying, even with a policy.
    b.set_policy(Some(deny_all.clone()));
    let ups = b.feed(open.as_bytes(), 1);
    assert_eq!(b.permissions().len(), 0, "answered once the replay ended");
    let notice = ups.iter().find_map(|u| match &u.event {
        Event::Notice { message } => Some(message.clone()),
        _ => None,
    });
    assert!(notice.unwrap().starts_with("Denied by policy"));
    let sent = String::from_utf8(b.take_transmit()).unwrap();
    assert!(sent.contains("\"behavior\":\"deny\""), "{sent}");

    // A rule that doesn't match leaves the request to the user.
    let mut c = Session::attach(s.spec().clone(), "c").unwrap();
    c.on_status(&format!("alive 1 {}", open.len()), 0);
    c.feed(open.as_bytes(), 1);
    let only_git = Policy {
        rules: vec![Rule {
            decision: Decision::Allow,
            tool: Some("shell".into()),
            path: None,
            command: Some("git".into()),
            read_only: false,
        }],
    };
    c.set_policy(Some(only_git));
    assert_eq!(c.permissions().len(), 1);
}

/// agy 1.5.25 escalating a shell call in `accept-edits`: the item and
/// the request say a person decides; once ACC's policy answers, the
/// item says the policy did, and the policy's notice says why it asked.
#[test]
fn agent_escalations_reach_the_item_and_the_policy_log() {
    use crate::policy::{Decision, Rule};
    let log = include_str!("../../tests/fixtures/acp/antigravity-1.5.25-autoreview.out.ndjson");
    let tool = "call_5838864953937064373";
    let escalated = Approval {
        approved_by: ApprovedBy::User,
        trigger: Some("default_fallback".into()),
        mode: Some("accept-edits".into()),
    };
    let (a, _) = attached(Harness::Antigravity, log, true);
    let item = a.transcript().get(tool).unwrap();
    assert_eq!(item.approval.as_ref(), Some(&escalated));

    // Up to the request, still waiting.
    let open: String = log
        .split_inclusive('\n')
        .scan(false, |asked, l| {
            let take = !*asked;
            *asked |= l.contains("session/request_permission");
            take.then(|| l.to_owned())
        })
        .collect();
    let (mut b, _) = attached(Harness::Antigravity, &open, true);
    assert_eq!(b.permissions().len(), 1);
    assert_eq!(b.permissions()[0].approval.as_ref(), Some(&escalated));
    let allow_all = Policy {
        rules: vec![Rule {
            decision: Decision::Allow,
            tool: None,
            path: None,
            command: None,
            read_only: false,
        }],
    };
    let ups = b.set_policy(Some(allow_all));
    assert!(b.permissions().is_empty());
    let notice = ups.iter().find_map(|u| match &u.event {
        Event::Notice { message } => Some(message.as_str()),
        _ => None,
    });
    assert_eq!(
        notice,
        Some("Allowed by policy: touch c.txt (escalated by the agent: default_fallback)")
    );
    assert!(
        ups.iter()
            .any(|u| matches!(&u.item, Some(ItemChange::Updated { id }) if id == tool))
    );
    let by_policy = Approval {
        approved_by: ApprovedBy::Policy,
        trigger: None,
        mode: Some("accept-edits".into()),
    };
    assert_eq!(b.transcript().get(tool).unwrap().approval, Some(by_policy));
    let sent = String::from_utf8(b.take_transmit()).unwrap();
    assert!(sent.contains("\"optionId\":\"allow\""), "{sent}");
}

/// Copilot 1.0.127 in manual mode asks about `ls` too, marked
/// read-only: a `read_only` rule answers that, and leaves the write.
#[test]
fn read_only_rule_allows_copilots_read_only_shell_commands() {
    use crate::policy::{Decision, Rule};
    let log = include_str!("../../tests/fixtures/acp/copilot-1.0.127-readonly.out.ndjson");
    // Up to the `n`th request, still waiting.
    let upto = |n: usize| -> String {
        let mut seen = 0;
        log.split_inclusive('\n')
            .take_while(|l| {
                let more = seen < n;
                seen += usize::from(l.contains("session/request_permission"));
                more
            })
            .collect()
    };
    let read_only = Policy {
        rules: vec![Rule {
            decision: Decision::Allow,
            tool: Some("shell".into()),
            path: None,
            command: None,
            read_only: true,
        }],
    };

    let (mut a, _) = attached(Harness::Copilot, &upto(1), true);
    assert_eq!(a.permissions().len(), 1);
    assert!(a.permissions()[0].read_only);
    let ups = a.set_policy(Some(read_only.clone()));
    assert!(a.permissions().is_empty());
    assert!(ups.iter().any(|u| matches!(&u.event,
        Event::Notice { message } if message == "Allowed by policy: ls")));
    let sent = String::from_utf8(a.take_transmit()).unwrap();
    assert!(sent.contains("\"optionId\":\"allow_once\""), "{sent}");

    let (mut b, _) = attached(Harness::Copilot, &upto(2), true);
    let waiting: Vec<_> = b
        .permissions()
        .iter()
        .map(|p| (p.title.as_str(), p.read_only))
        .collect();
    assert_eq!(waiting, [("echo hi > b.txt", false)]);
    b.set_policy(Some(read_only));
    assert_eq!(b.permissions().len(), 1, "a write is left to the user");
}

#[test]
fn session_ids_are_valid_and_dirs_resolve() {
    let id = new_session_id(Harness::Codex, &[0xff; 15]);
    assert_eq!(id.len(), "codex-".len() + 24);
    assert!(SessionDir::new(&id).is_some());
    assert_eq!(resolve_dir_script("~/a b"), "cd \"$HOME\"/'a b' && pwd -P\n");
}
