//! Replays recorded `codex app-server` sessions (0.162.1; the goal one 0.172.0) through the driver.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use super::*;
use crate::event::PlanStatus;
use crate::item::ItemDetail;

const HANDSHAKE: &str = include_str!("../../tests/fixtures/codex/handshake.ndjson");
const TURN: &str = include_str!("../../tests/fixtures/codex/turn-network-error.ndjson");
const SUBAGENT: &str = include_str!("../../tests/fixtures/codex/subagent-0.162.1.ndjson");
const GOAL: &str = include_str!("../../tests/fixtures/codex/goal-0.172.0.ndjson");
const THREAD: &str = "01a125ba-bc10-7a62-8401-c7b0088728d3";

fn replay(d: &mut CodexDriver, recording: &str) -> Vec<Event> {
    let mut out = Vec::new();
    for chunk in recording.as_bytes().chunks(733) {
        out.extend(d.on_output(chunk));
    }
    out
}

fn sent(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn started() -> CodexDriver {
    let mut d = CodexDriver::default();
    d.handshake();
    replay(&mut d, HANDSHAKE);
    d
}

fn feed(d: &mut CodexDriver, v: Value) -> Vec<Event> {
    d.on_output(&wire::line(&v))
}

fn option(d: &CodexDriver, id: OptionId) -> &OptionDef {
    d.options().iter().find(|o| o.id == id).unwrap()
}

#[test]
fn handshake_pipelines_initialize_thread_and_discovery() {
    let mut d = CodexDriver::new(CodexConfig {
        cwd: Some("/home/v/proj".into()),
        ..CodexConfig::default()
    });
    let msgs = sent(&d.handshake());
    let methods: Vec<_> = msgs.iter().map(|m| m["method"].as_str().unwrap()).collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "initialized",
            "thread/start",
            "model/list",
            "permissionProfile/list",
            "collaborationMode/list",
            "account/rateLimits/read",
            "skills/list"
        ]
    );
    assert!(msgs.iter().all(|m| m.get("jsonrpc").is_none()));
    assert_eq!(msgs[0]["params"]["capabilities"]["experimentalApi"], true);
    assert!(msgs[1].get("id").is_none());
    assert_eq!(msgs[2]["params"]["cwd"], "/home/v/proj");
    // Parameterless methods omit `params`.
    assert!(msgs[6].get("params").is_none());
}

#[test]
fn resume_uses_thread_resume() {
    let mut d = CodexDriver::new(CodexConfig {
        resume: Some(THREAD.into()),
        ..CodexConfig::default()
    });
    let msgs = sent(&d.handshake());
    assert_eq!(msgs[2]["method"], "thread/resume");
    assert_eq!(msgs[2]["params"]["threadId"], THREAD);
}

/// Approvals go to the user (ACC), never Codex's automatic reviewer, on
/// every thread ACC opens: start, resume, new and fork.
#[test]
fn every_thread_routes_approvals_to_the_user() {
    let reviewer = |msg: &Value| msg["params"]["approvalsReviewer"].clone();
    let mut d = CodexDriver::new(CodexConfig {
        approval_policy: Some("on-request".into()),
        ..CodexConfig::default()
    });
    let start = sent(&d.handshake());
    assert_eq!(start[2]["method"], "thread/start");
    assert_eq!(start[2]["params"]["approvalPolicy"], "on-request");
    assert_eq!(reviewer(&start[2]), "user");

    let mut d = CodexDriver::new(CodexConfig {
        resume: Some(THREAD.into()),
        ..CodexConfig::default()
    });
    let resume = sent(&d.handshake());
    assert_eq!(resume[2]["method"], "thread/resume");
    assert_eq!(reviewer(&resume[2]), "user");

    let mut d = started();
    let new = sent(&d.command(Command::New).unwrap());
    assert_eq!(reviewer(&new[0]), "user");
    let fork = sent(&d.command(Command::Fork).unwrap());
    assert_eq!(fork[0]["method"], "thread/fork");
    assert_eq!(reviewer(&fork[0]), "user");
}

#[test]
fn thread_name_is_the_title() {
    let mut d = CodexDriver::new(CodexConfig {
        resume: Some(THREAD.into()),
        ..CodexConfig::default()
    });
    let msgs = sent(&d.handshake());
    let events = feed(
        &mut d,
        json!({"id": msgs[2]["id"], "result": {"thread": {"id": THREAD, "name": "auth fix", "turns": []}}}),
    );
    assert!(events.contains(&Event::TitleChanged {
        title: "auth fix".into()
    }));
    let renamed = |d: &mut CodexDriver, thread: &str| {
        feed(
            d,
            json!({"method": "thread/name/updated", "params": {"threadId": thread, "threadName": "login fix"}}),
        )
    };
    assert_eq!(
        renamed(&mut d, THREAD),
        [Event::TitleChanged {
            title: "login fix".into()
        }]
    );
    // A subagent's thread is named on its own.
    assert_eq!(renamed(&mut d, "other"), []);
}

#[test]
fn recorded_handshake_starts_session_and_fills_options() {
    let mut d = CodexDriver::default();
    d.handshake();
    let events = replay(&mut d, HANDSHAKE);

    assert!(events.iter().any(|e| matches!(e,
        Event::SessionStarted { harness: Harness::Codex, native_id, model: Some(m) }
            if native_id == THREAD && m == "gpt-6.1-sol")));
    assert_eq!(d.thread_id(), Some(THREAD));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Notice { message } if message.contains("bubblewrap")))
    );
    // Missing ChatGPT auth for rate limits is not surfaced as an error.
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::Notice { message } if message.contains("rate limits")))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::StateChanged(s) if s.state == RunState::Idle))
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Unrecognized { .. })),
        "{events:#?}"
    );

    let model = option(&d, OptionId::Model);
    assert_eq!(model.current.as_deref(), Some("gpt-6.1-sol"));
    assert!(model.values.iter().any(|v| v == "gpt-6.1-sol"));
    let effort = option(&d, OptionId::Effort);
    assert!(effort.values.iter().any(|v| v == "high"));
    assert!(effort.current.is_some(), "falls back to the model default");
    assert_eq!(option(&d, OptionId::Mode).values, ["plan", "default"]);
    let perm = option(&d, OptionId::Permission);
    assert_eq!(
        perm.values,
        [
            ":read-only",
            ":workspace",
            ":danger-full-access",
            "untrusted",
            "on-request",
            "never"
        ]
    );
    assert_eq!(perm.current.as_deref(), Some(":read-only"));
}

#[test]
fn recorded_turn_streams_user_item_and_retry_state() {
    let mut d = CodexDriver::default();
    d.handshake();
    let events = replay(&mut d, TURN);
    let user = "01a125bb-51f4-75c3-a8d1-cd794f5996fe";
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ItemStarted { id, kind: ItemKind::UserMessage, .. } if id == user))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ItemDelta { id, text } if id == user && text == "hi"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ItemCompleted { id, .. } if id == user))
    );
    // Retries keep the turn working, with the retry message.
    assert!(events.iter().any(|e| matches!(e,
        Event::StateChanged(s) if matches!(s.state, RunState::Working { .. }) && s.message.as_deref() == Some("Reconnecting... 5/5"))));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Notice { message } if message.starts_with("Falling back")))
    );

    // A prompt during a running turn steers it.
    let steer = sent(&d.command(Command::prompt("also this")).unwrap());
    assert_eq!(steer[0]["method"], "turn/steer");
    assert_eq!(
        steer[0]["params"]["expectedTurnId"],
        "01a125bb-51ae-7f72-9283-b6d03498333d"
    );
    let interrupt = sent(&d.command(Command::Interrupt).unwrap());
    assert_eq!(interrupt[0]["method"], "turn/interrupt");
}

#[test]
fn mode_switch_keeps_developer_instructions() {
    let mut d = CodexDriver::new(CodexConfig {
        developer_instructions: Some("be terse".into()),
        ..CodexConfig::default()
    });
    d.handshake();
    replay(&mut d, HANDSHAKE);
    d.command(Command::SetOption {
        id: OptionId::Mode,
        value: "plan".into(),
    })
    .unwrap();
    let msgs = sent(&d.command(Command::prompt("go")).unwrap());
    let settings = &msgs[0]["params"]["collaborationMode"]["settings"];
    assert_eq!(settings["developer_instructions"], "be terse");

    // Without instructions configured, the field stays null.
    let mut d = started();
    d.command(Command::SetOption {
        id: OptionId::Mode,
        value: "plan".into(),
    })
    .unwrap();
    let msgs = sent(&d.command(Command::prompt("go")).unwrap());
    let settings = &msgs[0]["params"]["collaborationMode"]["settings"];
    assert!(settings["developer_instructions"].is_null());
}

#[test]
fn prompt_sends_turn_start_with_pending_option_changes_once() {
    let mut d = started();
    assert!(
        d.command(Command::SetOption {
            id: OptionId::Effort,
            value: "high".into()
        })
        .unwrap()
        .is_empty()
    );
    d.command(Command::SetOption {
        id: OptionId::Mode,
        value: "plan".into(),
    })
    .unwrap();
    d.command(Command::SetOption {
        id: OptionId::Permission,
        value: ":workspace".into(),
    })
    .unwrap();
    assert_eq!(option(&d, OptionId::Effort).current.as_deref(), Some("high"));
    assert_eq!(
        d.command(Command::SetOption {
            id: OptionId::Permission,
            value: ":root".into()
        }),
        Err(DriverError::InvalidOption(":root".into()))
    );

    let first = sent(&d.command(Command::prompt("go")).unwrap());
    let p = &first[0]["params"];
    assert_eq!(first[0]["method"], "turn/start");
    assert_eq!(p["threadId"], THREAD);
    assert_eq!(
        p["input"][0],
        json!({"type": "text", "text": "go", "text_elements": []})
    );
    assert_eq!(p["effort"], "high");
    assert_eq!(p["permissions"], ":workspace");
    assert_eq!(p["collaborationMode"]["mode"], "plan");
    assert_eq!(p["collaborationMode"]["settings"]["model"], "gpt-6.1-sol");

    // Codex keeps them sticky, so the next turn doesn't resend them.
    feed(
        &mut d,
        json!({"method": "turn/completed", "params": {"threadId": THREAD, "turn": {"id": "t1", "status": "completed"}}}),
    );
    let second = sent(&d.command(Command::prompt("again")).unwrap());
    assert!(second[0]["params"].get("effort").is_none());
    assert_eq!(option(&d, OptionId::Mode).current.as_deref(), Some("plan"));
}

#[test]
fn turn_lifecycle_and_sticky_done() {
    let mut d = started();
    let mut events = feed(
        &mut d,
        json!({"method": "turn/started", "params": {"threadId": THREAD, "turn": {"id": "t1"}}}),
    );
    events.extend(feed(
        &mut d,
        json!({"method": "item/started", "params": {"threadId": THREAD, "turnId": "t1",
        "item": {"type": "agentMessage", "id": "a1", "text": ""}}}),
    ));
    events.extend(feed(&mut d, json!({"method": "item/agentMessage/delta", "params": {"threadId": THREAD, "turnId": "t1", "itemId": "a1", "delta": "Hel"}})));
    events.extend(feed(
        &mut d,
        json!({"method": "item/completed", "params": {"threadId": THREAD, "turnId": "t1",
        "item": {"type": "agentMessage", "id": "a1", "text": "Hello"}}}),
    ));
    events.extend(feed(&mut d, json!({"method": "thread/tokenUsage/updated", "params": {"threadId": THREAD, "turnId": "t1", "tokenUsage": {
        "total": {"totalTokens": 120, "inputTokens": 100, "cachedInputTokens": 60, "cacheWriteInputTokens": 0, "outputTokens": 20, "reasoningOutputTokens": 5},
        "last": {"totalTokens": 90, "inputTokens": 80, "cachedInputTokens": 0, "cacheWriteInputTokens": 0, "outputTokens": 10, "reasoningOutputTokens": 0},
        "modelContextWindow": 258400}}})));
    events.extend(feed(&mut d, json!({"method": "turn/completed", "params": {"threadId": THREAD, "turn": {"id": "t1", "status": "completed"}}})));
    events.extend(feed(&mut d, json!({"method": "thread/status/changed", "params": {"threadId": THREAD, "status": {"type": "idle"}}})));

    assert!(events.contains(&Event::ItemStarted {
        id: "a1".into(),
        kind: ItemKind::AgentMessage,
        parent: None,
        detail: ItemDetail::Text,
        started_at_ms: None,
        native: json!({"type": "agentMessage", "id": "a1", "text": ""})
    }));
    assert!(events.contains(&Event::ItemDelta {
        id: "a1".into(),
        text: "Hel".into()
    }));
    assert!(events.contains(&Event::Usage(Usage {
        input_tokens: Some(100),
        output_tokens: Some(20),
        cache_read_tokens: Some(60),
        cache_write_tokens: Some(0),
        cost_usd: None,
        context_used: Some(90),
        context_window: Some(258_400),
        ..Usage::default()
    })));
    assert!(events.contains(&Event::TurnCompleted));
    let last_state = events.iter().rev().find_map(|e| match e {
        Event::StateChanged(s) => Some(s.state.clone()),
        _ => None,
    });
    assert_eq!(last_state, Some(RunState::Done));
    // No active turn: interrupt is a no-op.
    assert!(d.command(Command::Interrupt).unwrap().is_empty());
}

#[test]
fn stale_turn_completed_does_not_end_the_current_turn() {
    let mut d = started();
    feed(
        &mut d,
        json!({"method": "turn/started", "params": {"threadId": THREAD, "turn": {"id": "t1"}}}),
    );
    let interrupt = sent(&d.command(Command::Interrupt).unwrap());
    assert_eq!(interrupt[0]["method"], "turn/interrupt");
    let first = feed(
        &mut d,
        json!({"method": "turn/completed", "params": {"threadId": THREAD, "turn": {"id": "t1", "status": "interrupted"}}}),
    );
    assert!(first.contains(&Event::TurnCompleted));
    feed(
        &mut d,
        json!({"method": "turn/started", "params": {"threadId": THREAD, "turn": {"id": "t2"}}}),
    );
    // Older Codex replays the interrupted turn's completion late.
    let stale = feed(
        &mut d,
        json!({"method": "turn/completed", "params": {"threadId": THREAD, "turn": {"id": "t1", "status": "interrupted"}}}),
    );
    assert!(stale.is_empty());
    // The current turn is still interruptible, i.e. `turn_id` survived.
    let again = sent(&d.command(Command::Interrupt).unwrap());
    assert_eq!(again[0]["params"]["turnId"], "t2");
    let done = feed(
        &mut d,
        json!({"method": "turn/completed", "params": {"threadId": THREAD, "turn": {"id": "t2", "status": "completed"}}}),
    );
    assert!(done.contains(&Event::TurnCompleted));
}

#[test]
fn failed_turn_is_error_with_message() {
    let mut d = started();
    let events = feed(
        &mut d,
        json!({"method": "turn/completed", "params": {"threadId": THREAD,
        "turn": {"id": "t1", "status": "failed", "error": {"message": "stream disconnected\nmore"}}}}),
    );
    assert!(events.iter().any(|e| matches!(e,
        Event::StateChanged(s) if s.state == RunState::Error && s.message.as_deref() == Some("stream disconnected"))));
    // The state the turn ended in comes first, on every harness.
    assert_eq!(events.last(), Some(&Event::TurnCompleted));
}

#[test]
fn model_not_found_is_final_and_named() {
    let mut d = started();
    feed(
        &mut d,
        json!({"method": "turn/started", "params": {"threadId": THREAD, "turn": {"id": "t1"}}}),
    );
    let err = json!({"message": "The model `gpt-9` does not exist", "codexErrorInfo": "modelNotFound"});
    let events = feed(
        &mut d,
        json!({"method": "error", "params": {"threadId": THREAD, "turnId": "t1", "willRetry": false, "error": err}}),
    );
    assert_eq!(
        events,
        [Event::StateChanged(SessionState {
            state: RunState::Error,
            message: Some("Model not available: The model `gpt-9` does not exist".into()),
            source: StateSource::Native,
            observed_at_ms: 0,
        })]
    );
    // However the turn's completion reports it, the turn ends in error.
    let events = feed(
        &mut d,
        json!({"method": "turn/completed", "params": {"threadId": THREAD, "turn": {"id": "t1", "status": "completed"}}}),
    );
    assert_eq!(events, [Event::TurnCompleted]);

    // Kinds with fields are objects; their message stands alone.
    let err = json!({"message": "connection reset", "codexErrorInfo": {"httpConnectionFailed": {"httpStatusCode": 502}}});
    assert_eq!(turn_error(&err).as_deref(), Some("connection reset"));
    let err = json!({"message": "", "codexErrorInfo": "policyCapacityUnavailable"});
    assert_eq!(turn_error(&err).as_deref(), Some("No capacity for this model"));
    let err = json!({"message": "", "codexErrorInfo": "sessionBudgetExceeded"});
    assert_eq!(turn_error(&err).as_deref(), Some("Session budget reached"));
    let err = json!({"message": "", "codexErrorInfo": "bioPolicy"});
    assert_eq!(turn_error(&err).as_deref(), Some("Blocked by usage policy"));
    let err = json!({"message": "", "codexErrorInfo": "cyberPolicy"});
    assert_eq!(turn_error(&err).as_deref(), Some("Blocked by usage policy"));
    for (kind, scope) in [
        ("apiKeySpendLimitExceeded", "API key"),
        ("projectSpendLimitExceeded", "project"),
        ("organizationSpendLimitExceeded", "organization"),
    ] {
        let err = json!({"message": "", "codexErrorInfo": kind});
        let want = format!("API spend limit reached ({scope})");
        assert_eq!(turn_error(&err).as_deref(), Some(want.as_str()));
    }
    let err = json!({"message": "", "codexErrorInfo": "gatewaySpendLimitExceeded"});
    assert_eq!(turn_error(&err).as_deref(), Some("Gateway spend limit reached"));
    let err = json!({"message": "rate limit exceeded: slow down", "codexErrorInfo": "rateLimitExceeded"});
    assert_eq!(
        turn_error(&err).as_deref(),
        Some("Rate limited: rate limit exceeded: slow down")
    );

    // Retries that ran out on HTTP 429 (0.178): the deadline, when sent,
    // replaces the message.
    let too_many = |message: &str, status: u64| {
        json!({"message": message,
            "codexErrorInfo": {"responseTooManyFailedAttempts": {"httpStatusCode": status}}})
    };
    let err = too_many(
        "exceeded retry limit, last status: 429 Too Many Requests. Try again at 2026-12-21 22:30:00 UTC.",
        429,
    );
    assert_eq!(
        turn_error(&err).as_deref(),
        Some("Rate limited: try again at 2026-12-21 22:30:00 UTC")
    );
    let later = "exceeded retry limit, last status: 429 Too Many Requests. Try again later. \
        If this keeps happening, check your provider's rate limits.";
    let want = format!("Rate limited: {later}");
    assert_eq!(turn_error(&too_many(later, 429)).as_deref(), Some(want.as_str()));
    let err = too_many("", 429);
    assert_eq!(turn_error(&err).as_deref(), Some("Rate limited"));
    // Other statuses keep their bare message.
    let err = too_many("exceeded retry limit, last status: 503 Service Unavailable", 503);
    assert_eq!(
        turn_error(&err).as_deref(),
        Some("exceeded retry limit, last status: 503 Service Unavailable")
    );
}

#[test]
fn bio_policy_failure_is_final_and_named() {
    let mut d = started();
    let events = feed(
        &mut d,
        json!({"method": "turn/completed", "params": {"threadId": THREAD, "turn": {"id": "t1", "status": "failed",
        "error": {"message": "This request was flagged", "codexErrorInfo": "bioPolicy"}}}}),
    );
    assert!(events.iter().any(|e| matches!(e,
        Event::StateChanged(s) if s.state == RunState::Error
            && s.message.as_deref() == Some("Blocked by usage policy: This request was flagged"))));
    assert_eq!(events.last(), Some(&Event::TurnCompleted));
}

#[test]
fn cyber_policy_failure_is_final_and_named() {
    let mut d = started();
    let events = feed(
        &mut d,
        json!({"method": "turn/completed", "params": {"threadId": THREAD, "turn": {"id": "t1", "status": "failed",
        "error": {"message": "This request was flagged", "codexErrorInfo": "cyberPolicy"}}}}),
    );
    assert!(events.iter().any(|e| matches!(e,
        Event::StateChanged(s) if s.state == RunState::Error
            && s.message.as_deref() == Some("Blocked by usage policy: This request was flagged"))));
    assert_eq!(events.last(), Some(&Event::TurnCompleted));
}

#[test]
fn spend_limit_error_is_final_and_names_its_scope() {
    let mut d = started();
    let events = feed(
        &mut d,
        json!({"method": "error", "params": {"threadId": THREAD, "turnId": "t1", "willRetry": false,
        "error": {"message": "Spend limit exceeded", "codexErrorInfo": "projectSpendLimitExceeded"}}}),
    );
    assert!(events.iter().any(|e| matches!(e,
        Event::StateChanged(s) if s.state == RunState::Error
            && s.message.as_deref() == Some("API spend limit reached (project): Spend limit exceeded"))));
    // The failed completion that follows keeps the error and its label.
    let events = feed(
        &mut d,
        json!({"method": "turn/completed", "params": {"threadId": THREAD, "turn": {"id": "t1", "status": "failed",
        "error": {"message": "Spend limit exceeded", "codexErrorInfo": "projectSpendLimitExceeded"}}}}),
    );
    assert!(!events.iter().any(|e| matches!(e,
        Event::StateChanged(s) if s.state != RunState::Error)));
    assert_eq!(events.last(), Some(&Event::TurnCompleted));
}

#[test]
fn gateway_spend_limit_error_is_final_and_keeps_its_guidance() {
    let mut d = started();
    let error = json!({"message": "Your workspace hit its spend cap. Ask your admin to raise it.",
        "codexErrorInfo": "gatewaySpendLimitExceeded"});
    let events = feed(
        &mut d,
        json!({"method": "error", "params": {"threadId": THREAD, "turnId": "t1", "willRetry": false, "error": error}}),
    );
    assert!(events.iter().any(|e| matches!(e,
        Event::StateChanged(s) if s.state == RunState::Error
            && s.message.as_deref()
                == Some("Gateway spend limit reached: Your workspace hit its spend cap. Ask your admin to raise it."))));
    let events = feed(
        &mut d,
        json!({"method": "turn/completed", "params": {"threadId": THREAD, "turn": {"id": "t1", "status": "failed", "error": error}}}),
    );
    assert!(!events.iter().any(|e| matches!(e,
        Event::StateChanged(s) if s.state != RunState::Error)));
    assert_eq!(events.last(), Some(&Event::TurnCompleted));
}

#[test]
fn terminal_rate_limit_is_final_and_names_the_retry_time() {
    let mut d = started();
    let error = json!({
        "message": "exceeded retry limit, last status: 429 Too Many Requests. Try again at 2026-12-21 22:30:00 UTC.",
        "codexErrorInfo": {"responseTooManyFailedAttempts": {"httpStatusCode": 429}}});
    let events = feed(
        &mut d,
        json!({"method": "error", "params": {"threadId": THREAD, "turnId": "t1", "willRetry": false, "error": error}}),
    );
    assert!(events.iter().any(|e| matches!(e,
        Event::StateChanged(s) if s.state == RunState::Error
            && s.message.as_deref() == Some("Rate limited: try again at 2026-12-21 22:30:00 UTC"))));
    let events = feed(
        &mut d,
        json!({"method": "turn/completed", "params": {"threadId": THREAD, "turn": {"id": "t1", "status": "failed", "error": error}}}),
    );
    assert!(!events.iter().any(|e| matches!(e,
        Event::StateChanged(s) if s.state != RunState::Error)));
    assert_eq!(events.last(), Some(&Event::TurnCompleted));
}

#[test]
fn command_approval_round_trip() {
    let mut d = started();
    let events = feed(
        &mut d,
        json!({"id": 0, "method": "item/commandExecution/requestApproval", "params": {
        "kind": "command", "threadId": THREAD, "turnId": "t1", "itemId": "c1", "startedAtMs": 1,
        "environmentId": null, "command": "cargo test", "availableDecisions": ["accept", "decline", {"acceptWithExecpolicyAmendment": {}}]}}),
    );
    let (rid, title, options) = events
        .iter()
        .find_map(|e| match e {
            Event::PermissionRequested {
                request_id,
                title,
                options,
                ..
            } => Some((request_id.clone(), title.clone(), options.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(rid, "0");
    assert_eq!(title, "Run: cargo test");
    assert!(events.iter().any(|e| matches!(e, Event::PermissionRequested {
        detail: Some(crate::item::ItemDetail::Command { tool, command, .. }), ..
    } if tool == "commandExecution" && command == "cargo test")));
    assert_eq!(
        options.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
        ["accept", "decline"]
    );
    assert!(events.iter().any(|e| matches!(e, Event::StateChanged(s) if s.state == RunState::Blocked { kind: BlockKind::Permission })));

    assert_eq!(
        d.command(Command::AnswerPermission {
            request_id: rid.clone(),
            option_id: "maybe".into()
        }),
        Err(DriverError::InvalidOption("maybe".into()))
    );
    let reply = sent(
        &d.command(Command::AnswerPermission {
            request_id: rid.clone(),
            option_id: "accept".into(),
        })
        .unwrap(),
    );
    assert_eq!(reply[0], json!({"id": 0, "result": {"decision": "accept"}}));

    let events = feed(
        &mut d,
        json!({"method": "serverRequest/resolved", "params": {"threadId": THREAD, "requestId": 0}}),
    );
    assert!(events.is_empty(), "already answered here");
}

#[test]
fn request_resolved_elsewhere_is_reported() {
    let mut d = started();
    feed(
        &mut d,
        json!({"id": "r9", "method": "item/fileChange/requestApproval", "params": {
        "threadId": THREAD, "turnId": "t1", "itemId": "f1", "startedAtMs": 1}}),
    );
    let events = feed(
        &mut d,
        json!({"method": "serverRequest/resolved", "params": {"threadId": THREAD, "requestId": "r9"}}),
    );
    assert_eq!(
        events,
        [Event::PermissionResolved {
            request_id: "r9".into()
        }]
    );
}

#[test]
fn user_input_answers_every_question() {
    let mut d = started();
    feed(
        &mut d,
        json!({"id": 7, "method": "item/tool/requestUserInput", "params": {
        "threadId": THREAD, "turnId": "t1", "itemId": "u2", "isBlocking": true, "autoResolutionMs": null,
        "questions": [
            {"id": "q1", "header": "DB", "question": "Which DB?", "isOther": false, "isSecret": false,
                "options": [{"label": "Postgres", "description": ""}]},
            {"id": "q2", "header": "Name", "question": "Name it?", "isOther": true, "isSecret": false,
                "options": null}]}}),
    );
    let answers = vec![vec!["Postgres".to_owned()], vec!["acme".to_owned()]];
    let reply = sent(
        &d.command(Command::AnswerPermission {
            request_id: "7".into(),
            option_id: crate::question::encode(&answers),
        })
        .unwrap(),
    );
    assert_eq!(
        reply[0]["result"],
        json!({"answers": {"q1": {"answers": ["Postgres"]}, "q2": {"answers": ["acme"]}}})
    );
}

#[test]
fn user_input_and_permission_grants() {
    let mut d = started();
    feed(
        &mut d,
        json!({"id": 5, "method": "item/tool/requestUserInput", "params": {
        "threadId": THREAD, "turnId": "t1", "itemId": "u1", "isBlocking": true, "autoResolutionMs": null,
        "questions": [{"id": "q1", "header": "DB", "question": "Which DB?", "isOther": false, "isSecret": false,
            "options": [{"label": "Postgres", "description": ""}]}]}}),
    );
    let reply = sent(
        &d.command(Command::AnswerPermission {
            request_id: "5".into(),
            option_id: "Postgres".into(),
        })
        .unwrap(),
    );
    assert_eq!(
        reply[0]["result"],
        json!({"answers": {"q1": {"answers": ["Postgres"]}}})
    );

    feed(
        &mut d,
        json!({"id": 6, "method": "item/permissions/requestApproval", "params": {
        "threadId": THREAD, "turnId": "t1", "itemId": "p1", "environmentId": null, "startedAtMs": 1, "cwd": "/w",
        "reason": "needs network", "permissions": {"network": {"enabled": true}, "fileSystem": null}}}),
    );
    let reply = sent(
        &d.command(Command::AnswerPermission {
            request_id: "6".into(),
            option_id: "session".into(),
        })
        .unwrap(),
    );
    assert_eq!(
        reply[0]["result"],
        json!({"permissions": {"network": {"enabled": true}}, "scope": "session"})
    );
}

#[test]
fn unknown_server_requests_are_refused_not_ignored() {
    let mut d = started();
    let events = feed(
        &mut d,
        json!({"id": 11, "method": "item/tool/call", "params": {}}),
    );
    assert!(events.is_empty());
    let reply = sent(&d.poll_transmit());
    assert_eq!(reply[0]["id"], 11);
    assert_eq!(reply[0]["error"]["code"], -32601);
}

#[test]
fn canonical_commands_map_to_rpcs() {
    let mut d = started();
    let method = |d: &mut CodexDriver, c: Command| {
        sent(&d.command(c).unwrap())[0]["method"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert_eq!(
        method(&mut d, Command::Compact { hint: None }),
        "thread/compact/start"
    );
    assert_eq!(method(&mut d, Command::Fork), "thread/fork");
    assert_eq!(method(&mut d, Command::New), "thread/start");
    assert_eq!(
        method(&mut d, Command::Rename { name: "x".into() }),
        "thread/name/set"
    );
    assert_eq!(
        method(&mut d, Command::Shell { command: "ls".into() }),
        "thread/shellCommand"
    );
    let review = sent(
        &d.command(Command::Invoke {
            name: "review".into(),
            args: "focus on auth".into(),
        })
        .unwrap(),
    );
    assert_eq!(
        review[0]["params"]["target"],
        json!({"type": "custom", "instructions": "focus on auth"})
    );
    let review = sent(&d.command(Command::Review).unwrap());
    assert_eq!(review[0]["params"]["target"]["type"], "uncommittedChanges");
    let refresh = sent(&d.command(Command::Refresh).unwrap());
    assert_eq!(refresh.len(), 3);
}

#[test]
fn fork_switches_session() {
    let mut d = started();
    let req = sent(&d.command(Command::Fork).unwrap());
    let id = req[0]["id"].clone();
    let events = feed(
        &mut d,
        json!({"id": id, "result": {"thread": {"id": "new-thread", "turns": []}, "model": "gpt-6.1-sol"}}),
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::SessionStarted { native_id, .. } if native_id == "new-thread"))
    );
    assert_eq!(d.thread_id(), Some("new-thread"));
}

#[test]
fn skills_become_palette_entries_and_skill_items() {
    let mut d = started();
    // skills/list is request 7 of the handshake.
    let events = feed(
        &mut d,
        json!({"id": 7, "result": {"data": [{"cwd": "/w", "errors": [], "skills": [
        {"name": "deploy", "description": "Deploy the app", "path": "/w/.agents/skills/deploy/SKILL.md", "scope": "repo", "enabled": true, "pluginId": null},
        {"name": "off", "description": "", "path": "/x", "scope": "user", "enabled": false, "pluginId": null}]}]}}),
    );
    assert!(events.contains(&Event::CommandsChanged));
    let deploy = d.commands().iter().find(|c| c.name == "deploy").unwrap();
    assert_eq!(
        (deploy.source, &deploy.exec),
        (CommandSource::Skill, &Exec::SkillItem)
    );
    assert!(!d.commands().iter().any(|c| c.name == "off"));

    let turn = sent(
        &d.command(Command::Invoke {
            name: "deploy".into(),
            args: "staging".into(),
        })
        .unwrap(),
    );
    assert_eq!(
        turn[0]["params"]["input"][0],
        json!({"type": "skill", "name": "deploy", "path": "/w/.agents/skills/deploy/SKILL.md"})
    );
    assert_eq!(turn[0]["params"]["input"][1]["text"], "$deploy staging");
    assert!(matches!(
        d.command(Command::Invoke {
            name: "nope".into(),
            args: String::new()
        }),
        Err(DriverError::Unsupported { .. })
    ));

    // skills/changed triggers a refetch on the transmit queue.
    feed(&mut d, json!({"method": "skills/changed", "params": {}}));
    assert_eq!(sent(&d.poll_transmit())[0]["method"], "skills/list");
}

#[test]
fn rate_limits_become_quota() {
    let mut d = started();
    let events = feed(
        &mut d,
        json!({"method": "account/rateLimits/updated", "params": {"rateLimits": {
        "limitId": null, "limitName": null, "normalModelSlug": null,
        "primary": {"usedPercent": 42.0, "windowDurationMins": 300, "resetsAt": 1791652200},
        "secondary": {"usedPercent": 7.5, "windowDurationMins": 10080, "resetsAt": 1791853200},
        "credits": null, "individualLimit": null, "spendControlReached": null, "planType": "plus", "rateLimitReachedType": null}}}),
    );
    let Event::Quota(q) = &events[0] else {
        panic!("quota")
    };
    assert_eq!(q.plan.as_deref(), Some("plus"));
    assert_eq!(q.windows[0].used_percent, Some(42.0));
    assert_eq!(q.windows[1].window_minutes, Some(10080));
}

#[test]
fn account_updated_fills_the_quota_plan() {
    let mut d = started();
    feed(
        &mut d,
        json!({"method": "account/updated", "params": {"authMode": "chatgpt", "planType": "pro"}}),
    );
    let events = feed(
        &mut d,
        json!({"method": "account/rateLimits/updated", "params": {"rateLimits": {
        "primary": {"usedPercent": 1.0, "windowDurationMins": 300, "resetsAt": 1791652200}}}}),
    );
    let Event::Quota(q) = &events[0] else {
        panic!("quota")
    };
    assert_eq!(q.plan.as_deref(), Some("pro"));
}

#[test]
fn resumed_history_is_replayed_as_items() {
    let mut d = CodexDriver::new(CodexConfig {
        resume: Some("t".into()),
        ..CodexConfig::default()
    });
    d.handshake();
    let events = feed(
        &mut d,
        json!({"id": 2, "result": {"model": "gpt-6.1-sol", "thread": {"id": "t", "turns": [{"id": "u", "status": "completed", "items": [
        {"type": "userMessage", "id": "i1", "content": [{"type": "text", "text": "fix it", "text_elements": []}]},
        {"type": "agentMessage", "id": "i2", "text": "Fixed."}]}]}}}),
    );
    assert!(events.contains(&Event::ItemDelta {
        id: "i1".into(),
        text: "fix it".into()
    }));
    assert!(events.contains(&Event::ItemDelta {
        id: "i2".into(),
        text: "Fixed.".into()
    }));
    // Without images the item rides along untouched.
    assert_eq!(
        completed_native(&events, "i1"),
        &json!({"type": "userMessage", "id": "i1", "content": [{"type": "text", "text": "fix it", "text_elements": []}]})
    );
}

#[test]
fn resumed_history_images_are_refs_without_data_urls() {
    let mut d = CodexDriver::new(CodexConfig {
        resume: Some("t".into()),
        ..CodexConfig::default()
    });
    d.handshake();
    let events = feed(
        &mut d,
        json!({"id": 2, "result": {"model": "gpt-6.1-sol", "thread": {"id": "t", "turns": [{"id": "u", "status": "completed", "items": [
        {"type": "userMessage", "id": "i1", "content": [{"type": "image", "url": "data:image/png;base64,UE5H"}]}]}]}}}),
    );
    assert_eq!(
        crate::image::refs_of(started_native(&events, "i1")),
        [crate::image::ImageRef::of_bytes(Some("image/png"), b"PNG")]
    );
    assert_eq!(
        completed_native(&events, "i1")["content"],
        json!([{"type": "image"}])
    );
    assert!(!format!("{events:?}").contains("UE5H"));
}

#[test]
fn prompt_before_thread_is_queued_not_dropped() {
    let mut d = CodexDriver::default();
    let bytes = d.command(Command::prompt("x")).expect("queued");
    assert!(bytes.is_empty());

    d.handshake();
    replay(&mut d, HANDSHAKE);

    let msgs = sent(&d.poll_transmit());
    let turn = msgs
        .iter()
        .find(|m| m["method"] == "turn/start")
        .expect("the queued prompt went out once the thread opened");
    assert_eq!(turn["params"]["threadId"], THREAD);
    assert_eq!(turn["params"]["input"][0]["text"], "x");
}

#[test]
fn client_tag_makes_string_ids_and_attach_skips_initialize() {
    let mut d = CodexDriver::new(CodexConfig {
        client_tag: Some("ph".into()),
        ..CodexConfig::default()
    });
    let msgs = sent(&d.handshake());
    assert_eq!(msgs[0]["id"], "ph-1");
    let attach = sent(&d.attach_handshake());
    assert!(
        attach
            .iter()
            .all(|m| m["id"].as_str().is_some_and(|i| i.starts_with("ph-")))
    );
    let methods: Vec<_> = attach.iter().map(|m| m["method"].as_str().unwrap()).collect();
    assert!(
        !methods
            .iter()
            .any(|m| *m == "initialize" || m.starts_with("thread/"))
    );
    assert!(methods.contains(&"model/list"));
}

#[test]
fn late_client_adopts_thread_from_shared_log_and_ignores_foreign_errors() {
    let mut late = CodexDriver::new(CodexConfig {
        client_tag: Some("late".into()),
        ..CodexConfig::default()
    });
    let events = replay(&mut late, HANDSHAKE);
    assert_eq!(late.thread_id(), Some(THREAD));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::SessionStarted { native_id, .. } if native_id == THREAD))
    );
    assert!(feed(&mut late, json!({"id": 9, "error": {"message": "nope"}})).is_empty());
}

#[test]
fn turn_diff_is_typed() {
    let mut d = started();
    let events = feed(
        &mut d,
        json!({"method": "turn/diff/updated", "params": {"threadId": THREAD, "turnId": "t1", "diff": "diff --git a/x b/x\n"}}),
    );
    assert!(events.contains(&Event::TurnDiff {
        turn_id: Some("t1".into()),
        diff: "diff --git a/x b/x\n".into(),
    }));
}

#[test]
fn turn_plan_is_typed_and_other_threads_plans_are_not_ours() {
    let mut d = started();
    let events = feed(
        &mut d,
        json!({"method": "turn/plan/updated", "params": {"threadId": THREAD, "turnId": "t1",
            "explanation": "Two steps",
            "plan": [{"step": "Read", "status": "completed"}, {"step": "Write", "status": "inProgress"},
                     {"step": "Test", "status": "pending"}]}}),
    );
    let plan = events
        .iter()
        .find_map(|e| match e {
            Event::Plan(p) => Some(p),
            _ => None,
        })
        .expect("plan");
    assert_eq!(plan.explanation.as_deref(), Some("Two steps"));
    let entries: Vec<_> = plan
        .entries
        .iter()
        .map(|e| (e.content.as_str(), e.status))
        .collect();
    assert_eq!(
        entries,
        [
            ("Read", PlanStatus::Completed),
            ("Write", PlanStatus::InProgress),
            ("Test", PlanStatus::Pending)
        ]
    );
    let other = feed(
        &mut d,
        json!({"method": "turn/plan/updated", "params": {"threadId": "other", "turnId": "c1", "plan": []}}),
    );
    assert!(other.is_empty());
}

fn invoke(d: &mut CodexDriver, name: &str, args: &str) -> Result<Vec<Value>, DriverError> {
    d.command(Command::Invoke {
        name: name.into(),
        args: args.into(),
    })
    .map(|b| sent(&b))
}

fn panel(events: &[Event]) -> &Panel {
    events
        .iter()
        .find_map(|e| match e {
            Event::Panel(p) => Some(p),
            _ => None,
        })
        .unwrap_or_else(|| panic!("no panel in {events:?}"))
}

#[test]
fn option_commands_become_pickers() {
    let mut d = started();
    for (name, id) in [("model", OptionId::Model), ("effort", OptionId::Effort)] {
        let entry = d.commands().iter().find(|c| c.name == name).unwrap();
        assert_eq!(entry.input, CommandInput::Option { id });
    }
    let model = option(&d, OptionId::Model).values[0].clone();
    assert_eq!(invoke(&mut d, "model", &model).unwrap(), Vec::<Value>::new());
    assert_eq!(
        option(&d, OptionId::Model).current.as_deref(),
        Some(model.as_str())
    );
    assert!(matches!(
        invoke(&mut d, "effort", ""),
        Err(DriverError::MissingArgument(_))
    ));
}

#[test]
fn mcp_panel_lists_servers_and_logs_in() {
    let mut d = started();
    let req = invoke(&mut d, "mcp", "").unwrap();
    assert_eq!(req[0]["method"], "mcpServerStatus/list");
    assert_eq!(req[0]["params"]["detail"], "toolsAndAuthOnly");
    // Shapes from `codex app-server generate-ts` (ListMcpServerStatusResponse).
    let events = feed(
        &mut d,
        json!({"id": req[0]["id"], "result": {"data": [
            {"name": "linear", "tools": {"a": {}, "b": {}}, "resources": [], "resourceTemplates": [], "authStatus": "notLoggedIn"},
            {"name": "fs", "tools": {}, "resources": [], "resourceTemplates": [], "authStatus": "unsupported"},
        ], "nextCursor": null}}),
    );
    let p = panel(&events);
    assert_eq!(p.sections[0].rows[0].value.as_deref(), Some("2 tools"));
    assert_eq!(p.sections[0].rows[0].actions[0].args, "login linear");
    assert!(p.sections[0].rows[1].actions.is_empty());
    assert_eq!(p.sections[0].actions[0].args, "reload");

    let login = invoke(&mut d, "mcp", "login linear").unwrap();
    assert_eq!(login[0]["method"], "mcpServer/oauth/login");
    assert_eq!(login[0]["params"]["name"], "linear");
    let events = feed(
        &mut d,
        json!({"id": login[0]["id"], "result": {"authorizationUrl": "https://auth.example/x"}}),
    );
    assert!(events.contains(&Event::Notice {
        message: "Open to log in: https://auth.example/x".into()
    }));

    let reload = invoke(&mut d, "mcp", "reload").unwrap();
    assert_eq!(reload[0]["method"], "config/mcpServer/reload");
    feed(&mut d, json!({"id": reload[0]["id"], "result": {}}));
    assert_eq!(sent(&d.poll_transmit())[0]["method"], "mcpServerStatus/list");
}

#[test]
fn experimental_panel_toggles_features() {
    let mut d = started();
    let req = invoke(&mut d, "experimental", "").unwrap();
    let events = feed(
        &mut d,
        json!({"id": req[0]["id"], "result": {"data": [
            {"name": "web_search", "stage": "beta", "displayName": "Web search", "description": "Search the web",
             "announcement": null, "enabled": false, "defaultEnabled": false},
            {"name": "internal", "stage": "underDevelopment", "displayName": null, "description": null,
             "announcement": null, "enabled": false, "defaultEnabled": false},
        ], "nextCursor": null}}),
    );
    let rows = &panel(&events).sections[0].rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].label, "Web search");
    assert_eq!(rows[0].actions[0].args, "enable web_search");

    let set = invoke(&mut d, "experimental", "enable web_search").unwrap();
    assert_eq!(set[0]["method"], "experimentalFeature/enablement/set");
    assert_eq!(set[0]["params"]["enablement"]["web_search"], true);
}

#[test]
fn status_panel_shows_account_and_options() {
    let mut d = started();
    let req = invoke(&mut d, "status", "").unwrap();
    assert_eq!(req[0]["method"], "account/read");
    let events = feed(
        &mut d,
        json!({"id": req[0]["id"], "result": {"account": {"type": "chatgpt", "email": "v@example.com", "planType": "pro"}, "requiresOpenaiAuth": true}}),
    );
    let rows = &panel(&events).sections[0].rows;
    assert_eq!(rows[0].value.as_deref(), Some("ChatGPT (v@example.com)"));
    assert_eq!(rows[1].value.as_deref(), Some("pro"));
    assert!(rows.iter().any(|r| r.label == "Model"));
}

#[test]
fn prompts_with_images_are_data_url_inputs() {
    let mut d = started();
    let png = Attachment::from_bytes("image/png", b"PNG");
    let first = sent(
        &d.command(Command::Prompt {
            text: "what is this".into(),
            attachments: vec![png.clone()],
            synthetic: false,
        })
        .unwrap(),
    );
    assert_eq!(first[0]["method"], "turn/start");
    assert_eq!(
        first[0]["params"]["input"],
        json!([
            {"type": "text", "text": "what is this", "text_elements": []},
            {"type": "image", "url": "data:image/png;base64,UE5H"},
        ])
    );
    // Mid-turn the same input steers; an image-only prompt has no text item.
    feed(
        &mut d,
        json!({"method": "turn/started", "params": {"threadId": THREAD, "turn": {"id": "t1"}}}),
    );
    let steer = sent(
        &d.command(Command::Prompt {
            text: String::new(),
            attachments: vec![png],
            synthetic: false,
        })
        .unwrap(),
    );
    assert_eq!(steer[0]["method"], "turn/steer");
    assert_eq!(
        steer[0]["params"]["input"],
        json!([{"type": "image", "url": "data:image/png;base64,UE5H"}])
    );
    let events = feed(
        &mut d,
        json!({"method": "item/started", "params": {"threadId": THREAD, "turnId": "t1",
        "item": {"type": "userMessage", "id": "u9", "content": [{"type": "image", "url": "data:image/png;base64,UE5H"}]}}}),
    );
    assert!(events.contains(&Event::ItemDelta {
        id: "u9".into(),
        text: "[image]".into()
    }));
    // Codex's own item JSON gains the image refs.
    assert_eq!(
        crate::image::refs_of(started_native(&events, "u9")),
        [crate::image::ImageRef::of_bytes(Some("image/png"), b"PNG")]
    );
    assert_eq!(started_native(&events, "u9")["type"], "userMessage");
    // The bytes don't ride along: the data URL is gone, the block stays.
    assert_eq!(
        started_native(&events, "u9")["content"],
        json!([{"type": "image"}])
    );
    let done = feed(
        &mut d,
        json!({"method": "item/completed", "params": {"threadId": THREAD, "turnId": "t1",
        "item": {"type": "userMessage", "id": "u9", "content": [
            {"type": "text", "text": "and", "text_elements": []},
            {"type": "image", "image_url": "data:image/png;base64,UE5H"},
            {"type": "image", "url": "https://x/a.png"},
            {"type": "localImage", "path": "/w/a.png"}]}}}),
    );
    assert_eq!(
        completed_native(&done, "u9")["content"],
        json!([
            {"type": "text", "text": "and", "text_elements": []},
            {"type": "image"},
            {"type": "image", "url": "https://x/a.png"},
            {"type": "localImage", "path": "/w/a.png"},
        ])
    );
    assert!(!format!("{events:?}{done:?}").contains("UE5H"));
}

/// The `native` of item `id`'s completion.
fn completed_native<'a>(events: &'a [Event], id: &str) -> &'a serde_json::Value {
    events
        .iter()
        .find_map(|e| match e {
            Event::ItemCompleted { id: i, native, .. } if i == id => Some(native),
            _ => None,
        })
        .unwrap()
}

/// The `native` of item `id`'s start.
fn started_native<'a>(events: &'a [Event], id: &str) -> &'a serde_json::Value {
    events
        .iter()
        .find_map(|e| match e {
            Event::ItemStarted { id: i, native, .. } if i == id => Some(native),
            _ => None,
        })
        .unwrap()
}

/// Recorded from 0.162.1 (`acc run codex`): the parent spawns one subagent,
/// waits for it and reports what it said. The spawn is a `subAgentActivity`
/// naming the child thread, the child's items stream on that thread, and a
/// second `subAgentActivity` (`kind: completed`) says it stopped.
#[test]
fn recorded_subagent_is_one_item_with_its_childs_conversation() {
    use crate::transcript::{ItemStatus, Transcript};
    let mut d = CodexDriver::default();
    d.handshake();
    let mut t = Transcript::new();
    let mut events = Vec::new();
    for line in SUBAGENT.split_inclusive('\n') {
        for e in d.on_output(line.as_bytes()) {
            t.apply(&e);
            if matches!(e, Event::SessionStarted { .. }) {
                d.command(Command::prompt("spawn one")).unwrap();
            }
            events.push(e);
        }
    }
    assert!(
        !events.iter().any(|e| matches!(e, Event::Unrecognized { .. })),
        "{events:#?}"
    );
    let subs: Vec<_> = t
        .subagents()
        .filter(|i| i.native["type"] == "subAgentActivity")
        .collect();
    assert_eq!(subs.len(), 1, "the completion activity isn't an item of its own");
    let sub = subs[0];
    assert_eq!(sub.status, ItemStatus::Completed);
    let ItemDetail::Subagent {
        agent,
        child,
        status,
        output,
        model,
        ..
    } = sub.detail.clone()
    else {
        panic!()
    };
    assert_eq!(agent.as_deref(), Some("pong"));
    assert_eq!(child.as_deref(), Some("01a13c40-d0f6-7b91-8fb1-48b77d83bdfb"));
    assert_eq!(status.as_deref(), Some("completed"));
    assert_eq!(output.as_deref(), Some("pong"));
    assert_eq!(model.as_deref(), Some("gpt-6-luna"));
    // The child's reply belongs to the subagent, not the main conversation.
    let children: Vec<_> = t.children(&sub.id).collect();
    assert_eq!(children.len(), 1);
    assert_eq!(
        (children[0].kind, children[0].text.as_str()),
        (ItemKind::AgentMessage, "pong")
    );
    let top: Vec<_> = t
        .top_level()
        .filter(|i| i.kind == ItemKind::AgentMessage)
        .collect();
    assert_eq!(top.len(), 1);
    assert!(top[0].text.contains("pong"));
    // No idle flicker before the turn reports how it ended.
    let states: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::StateChanged(s) => Some(s.state.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(
        states,
        [
            RunState::Idle,
            RunState::Working { progress: None },
            RunState::Done
        ]
    );
    assert_eq!(events.last(), Some(&Event::TurnCompleted));
}

/// Frames shaped by the 0.128 app-server types (`collabAgentToolCall`,
/// `SessionSource.subAgent.thread_spawn`), which 0.162 still sends for
/// `wait`; the spawn itself is recorded above.
#[test]
fn collab_spawn_is_a_subagent_and_child_thread_items_belong_to_it() {
    use crate::transcript::Transcript;
    let mut d = started();
    let child = "019a0000-0000-7000-8000-00000000c41d";
    let mut t = Transcript::new();
    let apply = |events: Vec<Event>, t: &mut Transcript| {
        for e in &events {
            t.apply(e);
        }
        events
    };
    let spawn = json!({"type": "collabAgentToolCall", "id": "call_spawn", "tool": "spawnAgent",
        "status": "inProgress", "senderThreadId": THREAD, "receiverThreadIds": [],
        "prompt": "Count the lines in README.txt", "model": "gpt-6.1-sol", "reasoningEffort": null,
        "agentsStates": {}});
    apply(
        feed(
            &mut d,
            json!({"method": "item/started", "params": {"threadId": THREAD, "turnId": "t1", "item": spawn}}),
        ),
        &mut t,
    );
    // The child thread starts before the spawn item names it.
    let ev = apply(
        feed(
            &mut d,
            json!({"method": "thread/started", "params": {"thread": {"id": child,
        "source": {"subAgent": {"thread_spawn": {"parent_thread_id": THREAD, "depth": 1,
            "agent_path": null, "agent_nickname": "Lovelace", "agent_role": "explorer"}}}}}}),
        ),
        &mut t,
    );
    assert!(ev.iter().any(|e| matches!(e, Event::Native { kind, payload }
        if kind == "subagent_thread" && payload["parentItemId"] == "call_spawn")));
    let ev = apply(
        feed(
            &mut d,
            json!({"method": "item/started", "params": {"threadId": child, "turnId": "c1",
        "item": {"type": "commandExecution", "id": "child_cmd", "command": "wc -l README.txt", "cwd": "/w",
            "status": "inProgress", "aggregatedOutput": null, "exitCode": null}}}),
        ),
        &mut t,
    );
    assert!(
        ev.iter()
            .any(|e| matches!(e, Event::ItemStarted { id, parent: Some(p), .. }
        if id == "child_cmd" && p == "call_spawn"))
    );
    // The child thread's plan is the subagent's.
    let ev = feed(
        &mut d,
        json!({"method": "turn/plan/updated", "params": {"threadId": child, "turnId": "c1",
            "plan": [{"step": "Count", "status": "inProgress"}]}}),
    );
    assert!(ev.iter().any(|e| matches!(e, Event::Plan(p)
        if p.parent.as_deref() == Some("call_spawn") && p.entries[0].content == "Count")));
    // The child's turn doesn't move the parent's state.
    let ev = feed(
        &mut d,
        json!({"method": "turn/completed", "params": {"threadId": child,
        "turn": {"id": "c1", "items": [], "status": "completed"}}}),
    );
    assert!(
        !ev.iter()
            .any(|e| matches!(e, Event::TurnCompleted | Event::StateChanged(_)))
    );
    let mut done = spawn.clone();
    done["status"] = json!("completed");
    done["receiverThreadIds"] = json!([child]);
    done["agentsStates"] = json!({child: {"status": "completed", "message": "3 lines"}});
    apply(
        feed(
            &mut d,
            json!({"method": "item/completed", "params": {"threadId": THREAD, "turnId": "t1", "item": done}}),
        ),
        &mut t,
    );

    let sub = t.get("call_spawn").unwrap();
    assert_eq!(sub.kind, ItemKind::Subagent);
    let ItemDetail::Subagent {
        child: c,
        status,
        output,
        prompt,
        model,
        ..
    } = sub.detail.clone()
    else {
        panic!()
    };
    assert_eq!(c.as_deref(), Some(child));
    assert_eq!(status.as_deref(), Some("completed"));
    assert_eq!(output.as_deref(), Some("3 lines"));
    assert_eq!(prompt.as_deref(), Some("Count the lines in README.txt"));
    assert_eq!(model.as_deref(), Some("gpt-6.1-sol"));
    assert_eq!(t.children("call_spawn").count(), 1);
}

#[test]
fn restored_transcripts_keep_history_image_refs() {
    let mut d = CodexDriver::new(CodexConfig {
        resume: Some("t".into()),
        ..CodexConfig::default()
    });
    d.handshake();
    let events = feed(
        &mut d,
        json!({"id": 2, "result": {"model": "gpt-6.1-sol", "thread": {"id": "t", "turns": [{"id": "u", "status": "completed", "items": [
        {"type": "userMessage", "id": "i1", "content": [{"type": "image", "url": "data:image/png;base64,UE5H"}]}]}]}}}),
    );
    // The completion repeats the item without the refs; the transcript
    // keeps them, through a snapshot too.
    let mut t = crate::transcript::Transcript::new();
    for e in &events {
        t.apply(e);
    }
    let t: crate::transcript::Transcript = serde_json::from_str(&serde_json::to_string(&t).unwrap()).unwrap();
    assert_eq!(
        t.get("i1").unwrap().images,
        [crate::image::ImageRef::of_bytes(Some("image/png"), b"PNG")]
    );
}

#[test]
fn thread_goal_is_set_and_cleared() {
    let mut d = started();
    let events = feed(
        &mut d,
        json!({"method": "thread/goal/updated", "params": {"threadId": THREAD, "turnId": null,
            "goal": {"threadId": THREAD, "objective": "Make CI green", "status": "budgetLimited",
                "createdAt": 1, "updatedAt": 2, "timeUsedSeconds": 90, "tokensUsed": 1200,
                "tokenBudget": 1000}}}),
    );
    assert_eq!(
        events,
        [Event::Goal {
            goal: Some(Goal {
                objective: "Make CI green".into(),
                status: GoalStatus::BudgetLimited,
                tokens_used: Some(1200),
                token_budget: Some(1000),
                time_used_s: Some(90),
            })
        }]
    );
    let events = feed(
        &mut d,
        json!({"method": "thread/goal/cleared", "params": {"threadId": THREAD}}),
    );
    assert_eq!(events, [Event::Goal { goal: None }]);
    // Another thread's goal isn't this session's.
    let other = feed(
        &mut d,
        json!({"method": "thread/goal/cleared", "params": {"threadId": "other"}}),
    );
    assert!(other.is_empty());
}

/// `item/mcpToolCall/progress` in the 0.180 schema's shape:
/// `{threadId, turnId, itemId, message}`.
#[test]
fn mcp_progress_shows_on_the_running_call_until_it_or_its_turn_ends() {
    fn send(d: &mut CodexDriver, p: &mut crate::progress::Progress, v: Value) -> Vec<Event> {
        let events = feed(d, v);
        for e in &events {
            p.apply(e, 1, false);
        }
        events
    }
    let item = |status: &str| {
        json!({"type": "mcpToolCall", "id": "m1", "server": "ci", "tool": "deploy", "status": status,
            "arguments": {"path": "app"}, "result": null, "error": null})
    };
    let start = |turn: &str| json!({"method": "item/started", "params": {"threadId": THREAD, "turnId": turn, "item": item("inProgress")}});
    let message = |turn: &str, text: &str| {
        json!({"method": "item/mcpToolCall/progress",
            "params": {"threadId": THREAD, "turnId": turn, "itemId": "m1", "message": text}})
    };
    let turn_done = |turn: &str| {
        json!({"method": "turn/completed", "params": {"threadId": THREAD,
            "turn": {"id": turn, "status": "interrupted", "items": []}}})
    };
    let shown = |e: &Event| match e {
        Event::ItemUpdated {
            detail: ItemDetail::Tool { progress, .. },
            ..
        }
        | Event::ItemCompleted {
            detail: ItemDetail::Tool { progress, .. },
            ..
        } => progress.clone(),
        other => panic!("{other:?}"),
    };
    let label = |p: &crate::progress::Progress| p.activity.current.as_ref().unwrap().label.clone();

    let mut d = started();
    let mut p = crate::progress::Progress::new();
    // Unknown items have nothing to show it on.
    assert!(send(&mut d, &mut p, message("t1", "early")).is_empty());

    send(&mut d, &mut p, start("t1"));
    assert_eq!(label(&p), "ci/deploy: app");
    let events = send(&mut d, &mut p, message("t1", "Working"));
    assert_eq!(shown(&events[0]).as_deref(), Some("Working"));
    // The running calls survive a snapshot.
    let mut d: CodexDriver = serde_json::from_str(&serde_json::to_string(&d).unwrap()).unwrap();
    let events = send(&mut d, &mut p, message("t1", "Waiting for input"));
    assert_eq!(events.len(), 1);
    assert_eq!(shown(&events[0]).as_deref(), Some("Waiting for input"));
    assert_eq!(label(&p), "ci/deploy: Waiting for input");

    let events = send(
        &mut d,
        &mut p,
        json!({"method": "item/completed", "params": {"threadId": THREAD, "turnId": "t1", "item": item("completed")}}),
    );
    assert_eq!(shown(&events[0]), None);
    assert!(send(&mut d, &mut p, message("t1", "late")).is_empty());

    // An interrupted turn ends without `item/completed`; another turn's end
    // leaves the call alone.
    send(&mut d, &mut p, start("t2"));
    send(&mut d, &mut p, message("t2", "Waiting for input"));
    send(&mut d, &mut p, turn_done("t1"));
    assert_eq!(label(&p), "ci/deploy: Waiting for input");
    let events = send(&mut d, &mut p, turn_done("t2"));
    assert_eq!(shown(&events[0]), None, "cleared before the state changes");
    assert_eq!(label(&p), "ci/deploy: app");
    assert!(send(&mut d, &mut p, message("t2", "late")).is_empty());
}

#[test]
fn prompts_wait_for_in_flight_fork_and_new_thread() {
    let mut d = started();
    let fork = sent(&d.command(Command::Fork).unwrap());
    assert_eq!(fork[0]["method"], "thread/fork");

    // Prompt sent while `thread/fork` is in flight queues instead of hitting the old thread.
    assert!(d.command(Command::prompt("on forked")).unwrap().is_empty());

    let events = feed(
        &mut d,
        json!({"id": fork[0]["id"], "result": {"model": "gpt-6.1-sol", "thread": {"id": "thr-forked"}}}),
    );
    assert!(events.iter().any(|e| matches!(
        e,
        Event::SessionStarted { native_id, .. } if native_id == "thr-forked"
    )));
    let flushed = sent(&d.poll_transmit());
    assert_eq!(flushed.len(), 1);
    assert_eq!(flushed[0]["method"], "turn/start");
    assert_eq!(flushed[0]["params"]["threadId"], "thr-forked");
    assert_eq!(flushed[0]["params"]["input"][0]["text"], "on forked");

    // If a subsequent `thread/fork` fails, queued prompts still flush to the current thread.
    let fork2 = sent(&d.command(Command::Fork).unwrap());
    assert!(d.command(Command::prompt("still forked")).unwrap().is_empty());
    feed(
        &mut d,
        json!({"id": fork2[0]["id"], "error": {"code": -32000, "message": "cannot fork"}}),
    );
    let flushed = sent(&d.poll_transmit());
    assert_eq!(flushed.len(), 1);
    assert_eq!(flushed[0]["method"], "turn/start");
    assert_eq!(flushed[0]["params"]["threadId"], "thr-forked");
    assert_eq!(flushed[0]["params"]["input"][0]["text"], "still forked");
}

#[test]
fn mcp_tool_call_elicitation_is_a_permission_with_accept_and_policy_detail() {
    let mut d = started();
    let req = json!({
        "method": "mcpServer/elicitation/request",
        "id": 0,
        "params": {
            "threadId": THREAD,
            "turnId": "t1",
            "serverName": "acc_test",
            "mode": "form",
            "_meta": {
                "codex_approval_kind": "mcp_tool_call",
                "persist": ["session", "always"],
                "tool_name": "acc_ping",
                "tool_params": {"x": 1}
            },
            "message": "Allow the acc_test MCP server to run tool \"acc_ping\"?",
            "requestedSchema": {"type": "object", "properties": {}}
        }
    });
    let events = feed(&mut d, req);
    let (rid, options, kind, detail) = events
        .iter()
        .find_map(|e| match e {
            Event::PermissionRequested {
                request_id,
                options,
                kind,
                detail,
                ..
            } => Some((request_id.clone(), options.clone(), *kind, detail.clone())),
            _ => None,
        })
        .expect("permission requested");
    assert_eq!(rid, "0");
    assert_eq!(kind, BlockKind::Permission);
    assert_eq!(
        options.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
        ["accept", "accept_session", "accept_always", "decline", "cancel"]
    );
    assert_eq!(options[0].kind, Some(PermissionOptionKind::AllowOnce));
    assert_eq!(options[1].kind, Some(PermissionOptionKind::AllowAlways));
    assert_eq!(options[3].kind, Some(PermissionOptionKind::RejectOnce));
    assert!(matches!(
        detail,
        Some(crate::item::ItemDetail::Tool {
            ref tool,
            kind: crate::item::ToolKind::Mcp,
            ..
        }) if tool == "acc_test/acc_ping"
    ));

    // A policy matching `mcp` picks the AllowOnce option.
    let policy = crate::policy::Policy {
        rules: vec![crate::policy::Rule {
            decision: crate::policy::Decision::Allow,
            tool: Some("mcp".into()),
            path: None,
            command: None,
            read_only: false,
        }],
    };
    let pr = crate::policy::Request::new(None, detail.as_ref());
    assert_eq!(
        policy.decide(&pr, "/tmp"),
        Some((crate::policy::Decision::Allow, 0))
    );
    let chosen = crate::policy::option_for(crate::policy::Decision::Allow, &options).unwrap();
    assert_eq!(chosen.id, "accept");

    let reply = sent(
        &d.command(Command::AnswerPermission {
            request_id: rid,
            option_id: "accept".into(),
        })
        .unwrap(),
    );
    assert_eq!(
        reply[0],
        json!({"id": 0, "result": {"action": "accept", "content": {}, "_meta": null}})
    );

    // Persisted session approval carries `_meta.persist`.
    feed(
        &mut d,
        json!({
            "method": "mcpServer/elicitation/request",
            "id": 1,
            "params": {
                "threadId": THREAD,
                "serverName": "acc_test",
                "mode": "form",
                "_meta": {"codex_approval_kind": "mcp_tool_call", "persist": ["session"], "tool_name": "acc_ping"},
                "message": "Allow?",
                "requestedSchema": {"type": "object", "properties": {}}
            }
        }),
    );
    assert!(matches!(
        d.command(Command::AnswerPermission {
            request_id: "1".into(),
            option_id: "accept_always".into(),
        }),
        Err(DriverError::InvalidOption(_))
    ));
    let reply = sent(
        &d.command(Command::AnswerPermission {
            request_id: "1".into(),
            option_id: "accept_session".into(),
        })
        .unwrap(),
    );
    assert_eq!(
        reply[0],
        json!({"id": 1, "result": {"action": "accept", "content": {}, "_meta": {"persist": "session"}}})
    );

    // A non-empty form elicitation without approval metadata stays a Question without accept.
    let events = feed(
        &mut d,
        json!({
            "method": "mcpServer/elicitation/request",
            "id": 2,
            "params": {
                "threadId": THREAD,
                "serverName": "other",
                "mode": "form",
                "message": "Enter token",
                "requestedSchema": {"type": "object", "properties": {"token": {"type": "string"}}}
            }
        }),
    );
    assert!(events.iter().any(|e| matches!(
        e,
        Event::PermissionRequested {
            kind: BlockKind::Question,
            options,
            detail: None,
            ..
        } if options.iter().map(|o| o.id.as_str()).collect::<Vec<_>>() == ["decline", "cancel"]
    )));
    assert!(matches!(
        d.command(Command::AnswerPermission {
            request_id: "2".into(),
            option_id: "accept".into(),
        }),
        Err(DriverError::InvalidOption(_))
    ));
}

/// Recorded from 0.172.0: `thread/goal/set` (what `/goal` sends) on an idle
/// thread starts a turn by itself; the agent works the goal in steps, marks
/// it `complete`, and `thread/goal/clear` after the turn clears it. 0.172
/// offers no `update_plan` tool, so the turn has no `turn/plan/updated`.
#[test]
fn recorded_goal_is_tracked_in_progress() {
    use crate::progress::Progress;
    let mut d = CodexDriver::default();
    d.handshake();
    let mut progress = Progress::new();
    let mut goals = Vec::new();
    let mut events = Vec::new();
    for (at, line) in (0u64..).zip(GOAL.split_inclusive('\n')) {
        for e in d.on_output(line.as_bytes()) {
            progress.apply(&e, at, false);
            if matches!(e, Event::Goal { .. }) {
                goals.push(progress.goal.clone());
            }
            events.push(e);
        }
    }
    assert!(
        !events.iter().any(|e| matches!(e, Event::Unrecognized { .. })),
        "{events:#?}"
    );
    let goal = |status, time_used_s| {
        Some(Goal {
            objective: "Work out 6*7, then 12*12, then report both results, one step at a time.".into(),
            status,
            tokens_used: Some(0),
            token_budget: None,
            time_used_s: Some(time_used_s),
        })
    };
    assert_eq!(
        goals,
        [
            goal(GoalStatus::Active, 0),
            goal(GoalStatus::Active, 4),
            goal(GoalStatus::Complete, 4),
            None,
        ]
    );
    // The goal's turn is the session's only one, and it ended.
    assert_eq!(progress.activity.turns, 1);
    assert_eq!(progress.activity.turn_started_ms, None);
    // No plan: no counts, percent or current step.
    assert_eq!(progress.plan, None);
    assert_eq!(progress.counts(), None);
    assert_eq!(progress.percent(), None);
    assert_eq!(progress.current_step(), None);
    assert!(!events.iter().any(|e| matches!(e, Event::Plan(_))));
}
