//! Replay tests: scripted agent traffic in, events and wire bytes out. The
//! message shapes follow the ACP 1.8.0 schema and what Copilot 1.0.95 sent
//! when probed (see `research/commands-and-options/cursor-copilot.md`).

use serde_json::{Value, json};

use super::helpers::{delay, reset_time};
use super::*;
use crate::command::{Apply, OptionId};
use crate::event::{ItemStatus, PlanEntry, PlanPriority, PlanStatus};
use crate::item::ItemDetail;

fn driver(harness: Harness, start: Start) -> AcpDriver {
    AcpDriver::new(harness, AcpConfig::new("/home/v/proj", start))
}

fn driver_with_model(harness: Harness, start: Start, model: &str) -> AcpDriver {
    let mut cfg = AcpConfig::new("/home/v/proj", start);
    cfg.model = Some(model.to_owned());
    AcpDriver::new(harness, cfg)
}

/// Parses NDJSON the driver wrote.
fn sent(bytes: &[u8]) -> Vec<Value> {
    std::str::from_utf8(bytes)
        .expect("utf8")
        .lines()
        .map(|l| serde_json::from_str(l).expect("json line"))
        .collect()
}

fn one(bytes: &[u8]) -> Value {
    let mut v = sent(bytes);
    assert_eq!(v.len(), 1, "expected one message, got {v:?}");
    v.remove(0)
}

fn feed(d: &mut AcpDriver, msgs: &[Value]) -> Vec<Event> {
    let mut bytes = Vec::new();
    for m in msgs {
        bytes.extend(serde_json::to_vec(m).expect("json"));
        bytes.push(b'\n');
    }
    d.on_output(&bytes)
}

fn update(session: &str, update: Value) -> Value {
    json!({ "jsonrpc": "2.0", "method": "session/update", "params": { "sessionId": session, "update": update } })
}

fn result(id: impl Into<Value>, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id.into(), "result": result })
}

fn states(events: &[Event]) -> Vec<RunState> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::StateChanged(s) => Some(s.state.clone()),
            _ => None,
        })
        .collect()
}

fn working() -> RunState {
    RunState::Working { progress: None }
}

fn text_chunk(kind: &str, text: &str) -> Value {
    json!({ "sessionUpdate": kind, "content": { "type": "text", "text": text } })
}

fn init_result(caps: Value) -> Value {
    json!({
        "protocolVersion": 1,
        "agentCapabilities": caps,
        "authMethods": [{ "id": "copilot-login", "name": "Log in with Copilot" }],
        "agentInfo": { "name": "copilot", "version": "1.0.95" },
    })
}

fn copilot_session(session: &str) -> Value {
    json!({
        "sessionId": session,
        "configOptions": [
            { "id": "mode", "name": "Mode", "category": "mode", "type": "select",
              "currentValue": "https://agentclientprotocol.com/protocol/session-modes#agent",
              "options": [
                { "value": "https://agentclientprotocol.com/protocol/session-modes#agent", "name": "Agent" },
                { "value": "https://agentclientprotocol.com/protocol/session-modes#plan", "name": "Plan" } ] },
            { "id": "model", "name": "Model", "category": "model", "type": "select",
              "currentValue": "gpt-5.4",
              "options": [ { "value": "gpt-5.4", "name": "GPT-5.4" }, { "value": "claude-sonnet-5", "name": "Sonnet" } ] },
            { "id": "allow_all", "name": "Allow all", "category": "permissions", "type": "boolean", "currentValue": false }
        ]
    })
}

/// Runs `initialize` and `session/new` for a Copilot-like agent.
fn antigravity_session(session: &str, mode: &str) -> Value {
    json!({
        "sessionId": session,
        "configOptions": [
            { "id": "mode", "name": "Mode", "category": "mode", "type": "select",
              "currentValue": mode,
              "options": [ { "value": "default", "name": "Default" },
                           { "value": "accept-edits", "name": "Accept edits" },
                           { "value": "auto", "name": "Auto" } ] }
        ]
    })
}

fn open_antigravity(permission: Option<&str>, opened_in: &str) -> (AcpDriver, Vec<Value>) {
    let mut cfg = AcpConfig::new("/home/v/proj", Start::New);
    cfg.permission = permission.map(str::to_owned);
    let mut d = AcpDriver::new(Harness::Antigravity, cfg);
    let init = one(&d.handshake());
    feed(&mut d, &[result(init["id"].clone(), init_result(json!({})))]);
    let new = one(&d.poll_transmit());
    feed(
        &mut d,
        &[result(new["id"].clone(), antigravity_session("s1", opened_in))],
    );
    let out = sent(&d.poll_transmit());
    (d, out)
}

#[test]
fn antigravity_starts_in_default_mode_unless_asked() {
    // agy 1.5.7 opens in Auto; with no permission configured acc sets `default`.
    let (_, out) = open_antigravity(None, "auto");
    assert_eq!(out.len(), 1);
    assert_eq!(out[0]["method"], "session/set_config_option");
    assert_eq!(
        out[0]["params"],
        json!({ "sessionId": "s1", "configId": "mode", "value": "default" })
    );

    // Already in the wanted mode: nothing to send.
    assert!(open_antigravity(None, "default").1.is_empty());

    // Configured permissions map onto agy's modes.
    for (given, mode) in [
        ("auto", "auto"),
        ("yolo", "auto"),
        ("accept-edits", "accept-edits"),
        ("ask", "default"),
    ] {
        let (_, out) = open_antigravity(Some(given), "default");
        let want = if mode == "default" { 0 } else { 1 };
        assert_eq!(out.len(), want, "{given}");
        if want == 1 {
            assert_eq!(out[0]["params"]["value"], mode, "{given}");
        }
    }
}

/// agy with `caps` advertised, its session open in `auto`.
fn antigravity_with(caps: Value) -> AcpDriver {
    let mut cfg = AcpConfig::new("/home/v/proj", Start::New);
    cfg.permission = Some("auto".into());
    let mut d = AcpDriver::new(Harness::Antigravity, cfg);
    let init = one(&d.handshake());
    feed(&mut d, &[result(init["id"].clone(), init_result(caps))]);
    let new = one(&d.poll_transmit());
    feed(
        &mut d,
        &[result(new["id"].clone(), antigravity_session("s1", "auto"))],
    );
    d.poll_transmit();
    d
}

fn reviewed_call(id: &str, review: Value) -> Value {
    update(
        "s1",
        json!({ "sessionUpdate": "tool_call", "toolCallId": id, "name": "run_command",
                "kind": "execute", "title": "ls", "status": "in_progress",
                "rawInput": { "CommandLine": "ls" },
                "_meta": { "antigravity": { "autoReview": review } } }),
    )
}

fn approvals(events: &[Event]) -> Vec<(&str, &Approval)> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::ItemApproval { id, approval } => Some((id.as_str(), approval)),
            _ => None,
        })
        .collect()
}

#[test]
fn antigravity_auto_review_says_who_approved() {
    let caps = json!({ "_meta": { "antigravity": { "autoReview": true } } });
    let mut d = antigravity_with(caps);
    // A call its review let through (agy 1.5.25's release notes; `escalated`
    // is the decision recorded in `tests/fixtures/acp`).
    let events = feed(
        &mut d,
        &[reviewed_call(
            "c1",
            json!({ "decision": "approved", "mode": "auto" }),
        )],
    );
    let agent = Approval {
        approved_by: ApprovedBy::Agent,
        trigger: None,
        mode: Some("auto".into()),
    };
    assert_eq!(approvals(&events), [("c1", &agent)]);
    let started = events.iter().position(|e| matches!(e, Event::ItemStarted { .. }));
    let approved = events
        .iter()
        .position(|e| matches!(e, Event::ItemApproval { .. }));
    assert!(started < approved);

    // The same verdict again isn't news; an escalation is.
    let same = update(
        "s1",
        json!({ "sessionUpdate": "tool_call_update", "toolCallId": "c1", "status": "in_progress",
                "_meta": { "antigravity": { "autoReview": { "decision": "approved", "mode": "auto" } } } }),
    );
    assert!(approvals(&feed(&mut d, &[same])).is_empty());
    let events = feed(
        &mut d,
        &[
            json!({ "jsonrpc": "2.0", "id": 5, "method": "session/request_permission", "params": {
            "sessionId": "s1",
            "toolCall": { "toolCallId": "c2", "title": "rm -rf build", "kind": "execute",
                          "rawInput": { "CommandLine": "rm -rf build" } },
            "options": [ { "optionId": "allow", "name": "Allow", "kind": "allow_once" } ],
            "_meta": { "antigravity": { "autoReview": {
                "decision": "escalated", "mode": "auto", "trigger": { "type": "destructive" } } } }
        } }),
        ],
    );
    let user = Approval {
        approved_by: ApprovedBy::User,
        trigger: Some("destructive".into()),
        mode: Some("auto".into()),
    };
    assert_eq!(approvals(&events), [("c2", &user)]);
    assert!(events.iter().any(|e| matches!(e,
        Event::PermissionRequested { approval: Some(a), .. } if *a == user)));

    // Without the capability, `_meta` is left to `native`.
    let mut d = antigravity_with(json!({}));
    let events = feed(&mut d, &[reviewed_call("c1", json!({ "decision": "escalated" }))]);
    assert!(approvals(&events).is_empty());
}

fn ready_copilot() -> AcpDriver {
    let mut d = driver(Harness::Copilot, Start::New);
    let init = one(&d.handshake());
    feed(
        &mut d,
        &[result(
            init["id"].clone(),
            init_result(json!({ "loadSession": true })),
        )],
    );
    let new = one(&d.poll_transmit());
    feed(
        &mut d,
        &[
            update(
                "s1",
                json!({ "sessionUpdate": "available_commands_update", "availableCommands": [
                    { "name": "compact", "description": "Summarize the conversation" },
                    { "name": "rename", "description": "Rename the session", "input": { "hint": "name" } },
                    { "name": "review", "description": "Review changes" } ] }),
            ),
            result(new["id"].clone(), copilot_session("s1")),
        ],
    );
    d
}

#[test]
fn handshake_opens_a_new_session() {
    let mut d = driver(Harness::Copilot, Start::New);
    let init = one(&d.handshake());
    assert_eq!(init["method"], "initialize");
    assert_eq!(init["id"], "acc-0");
    assert_eq!(init["params"]["protocolVersion"], 1);
    assert_eq!(init["params"]["clientCapabilities"]["fs"]["readTextFile"], false);
    assert!(d.handshake().is_empty(), "initialize is sent once");

    let events = feed(
        &mut d,
        &[result("acc-0", init_result(json!({ "loadSession": true })))],
    );
    assert!(events.is_empty());
    let new = one(&d.poll_transmit());
    assert_eq!(new["method"], "session/new");
    assert_eq!(new["params"]["cwd"], "/home/v/proj");
    assert_eq!(new["params"]["mcpServers"], json!([]));

    // Commands for the new session can arrive before its response.
    let events = feed(
        &mut d,
        &[
            update(
                "s1",
                json!({ "sessionUpdate": "available_commands_update",
                        "availableCommands": [{ "name": "compact", "description": "Compact" }] }),
            ),
            result(new["id"].clone(), copilot_session("s1")),
        ],
    );
    assert_eq!(events[0], Event::CommandsChanged);
    assert!(events.contains(&Event::SessionStarted {
        harness: Harness::Copilot,
        native_id: "s1".into(),
        model: Some("gpt-5.4".into()),
    }));
    assert_eq!(states(&events), [RunState::Idle]);
    assert_eq!(d.session_id(), Some("s1"));
    assert_eq!(d.auth_methods()[0].id, "copilot-login");

    let names: Vec<_> = d.commands().iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        ["compact", "interrupt", "new", "model", "mode", "permissions"]
    );
    assert_eq!(d.commands()[0].exec, Exec::Text);
    assert_eq!(d.commands()[1].source, CommandSource::Acc);
    // Copilot reports model, mode and allow-all as options: each gets a picker.
    assert_eq!(
        d.commands()[3].input,
        CommandInput::Option { id: OptionId::Model }
    );

    let ids: Vec<_> = d.options().iter().map(|o| o.id).collect();
    assert_eq!(ids, [OptionId::Mode, OptionId::Model, OptionId::Permission]);
}

fn opencode_session(session: &str, current_model: &str) -> Value {
    json!({
        "sessionId": session,
        "configOptions": [
            { "id": "model", "name": "Model", "category": "model", "type": "select",
              "currentValue": current_model,
              "options": [
                { "value": "mock/mock-1", "name": "Mock" },
                { "value": "github-copilot/claude-sonnet-5", "name": "Sonnet" } ] },
            { "id": "mode", "name": "Session Mode", "category": "mode", "type": "select",
              "currentValue": "build",
              "options": [ { "value": "build", "name": "build" }, { "value": "plan", "name": "plan" } ] }
        ]
    })
}

#[test]
fn startup_model_is_applied_as_a_config_option_for_opencode() {
    // opencode takes no `--model` flag (see `launch_spec`); the agent opens
    // with its own default and the driver has to switch it itself.
    let mut d = driver_with_model(Harness::Opencode, Start::New, "github-copilot/claude-sonnet-5");
    let init = one(&d.handshake());
    feed(&mut d, &[result(init["id"].clone(), init_result(json!({})))]);
    let new = one(&d.poll_transmit());

    let events = feed(
        &mut d,
        &[result(new["id"].clone(), opencode_session("s1", "mock/mock-1"))],
    );
    assert!(
        events.contains(&Event::SessionStarted {
            harness: Harness::Opencode,
            native_id: "s1".into(),
            model: Some("mock/mock-1".into()),
        }),
        "reports the model the agent actually opened with"
    );

    let set = one(&d.poll_transmit());
    assert_eq!(set["method"], "session/set_config_option");
    assert_eq!(
        set["params"],
        json!({ "sessionId": "s1", "configId": "model", "value": "github-copilot/claude-sonnet-5" })
    );

    let mut after = opencode_session("s1", "mock/mock-1");
    after["configOptions"][0]["currentValue"] = json!("github-copilot/claude-sonnet-5");
    let events = feed(
        &mut d,
        &[result(
            set["id"].clone(),
            json!({ "configOptions": after["configOptions"] }),
        )],
    );
    assert_eq!(events, [Event::OptionsChanged]);
    assert_eq!(
        d.options()
            .iter()
            .find(|o| o.id == OptionId::Model)
            .expect("model")
            .current
            .as_deref(),
        Some("github-copilot/claude-sonnet-5")
    );

    // A second session (e.g. `Command::New`) opening with the agent's
    // default again gets switched back to the configured model too.
    let new2 = one(&d.command(Command::New).expect("new"));
    let events = feed(
        &mut d,
        &[result(new2["id"].clone(), opencode_session("s2", "mock/mock-1"))],
    );
    assert!(events.contains(&Event::SessionStarted {
        harness: Harness::Opencode,
        native_id: "s2".into(),
        model: Some("mock/mock-1".into()),
    }));
    let set2 = one(&d.poll_transmit());
    assert_eq!(set2["params"]["sessionId"], "s2");
    assert_eq!(set2["params"]["value"], "github-copilot/claude-sonnet-5");
}

fn listed(session: &str, title: &str) -> Value {
    json!({ "sessions": [
        { "sessionId": "other", "cwd": "/home/v/proj", "title": "Someone else's" },
        { "sessionId": session, "cwd": "/home/v/proj", "title": title } ] })
}

#[test]
fn opencode_names_are_read_from_session_list_after_a_turn() {
    // opencode 2.0.14 names sessions but sends no `session_info_update`.
    let mut d = driver(Harness::Opencode, Start::New);
    let init = one(&d.handshake());
    feed(
        &mut d,
        &[result(
            init["id"].clone(),
            init_result(json!({ "sessionCapabilities": { "list": {} } })),
        )],
    );
    let new = one(&d.poll_transmit());
    feed(
        &mut d,
        &[result(new["id"].clone(), opencode_session("s1", "mock/mock-1"))],
    );
    let _ = d.poll_transmit();

    // Still the placeholder (a turn cancelled before opencode titled it):
    // asked again after the next turn.
    for title in [
        "New session - 2026-10-22T22:42:19.221Z",
        "Norway capital question",
    ] {
        let prompt = one(&d.command(Command::prompt("Capital of Norway?")).expect("prompt"));
        feed(
            &mut d,
            &[result(prompt["id"].clone(), json!({ "stopReason": "end_turn" }))],
        );
        let list = one(&d.poll_transmit());
        assert_eq!(list["method"], "session/list");
        assert_eq!(list["params"], json!({ "cwd": "/home/v/proj" }));
        let events = feed(&mut d, &[result(list["id"].clone(), listed("s1", title))]);
        let named = events.contains(&Event::TitleChanged { title: title.into() });
        assert_eq!(named, !title.starts_with("New session"), "{events:?}");
    }

    // Named: no more asking.
    let prompt = one(&d.command(Command::prompt("And Sweden?")).expect("prompt"));
    feed(
        &mut d,
        &[result(prompt["id"].clone(), json!({ "stopReason": "end_turn" }))],
    );
    assert!(d.poll_transmit().is_empty());

    // Another client sharing the agent reads the name from the same reply.
    let mut late = driver(Harness::Opencode, Start::Attach);
    feed(
        &mut late,
        &[
            result("phone-1", opencode_session("s1", "mock/mock-1")),
            result("phone-2", listed("s1", "Norway capital question")),
        ],
    );
    let events = feed(&mut late, &[result("phone-3", listed("s1", "Renamed"))]);
    assert!(events.contains(&Event::TitleChanged {
        title: "Renamed".into()
    }));
}

#[test]
fn agents_that_push_names_are_not_asked() {
    let mut d = driver(Harness::Copilot, Start::New);
    let init = one(&d.handshake());
    feed(
        &mut d,
        &[result(
            init["id"].clone(),
            init_result(json!({ "sessionCapabilities": { "list": {} } })),
        )],
    );
    let new = one(&d.poll_transmit());
    feed(&mut d, &[result(new["id"].clone(), copilot_session("s1"))]);
    let _ = d.poll_transmit();
    let prompt = one(&d.command(Command::prompt("hi")).expect("prompt"));
    let events = feed(
        &mut d,
        &[
            update(
                "s1",
                json!({ "sessionUpdate": "session_info_update", "title": "Greeting" }),
            ),
            result(prompt["id"].clone(), json!({ "stopReason": "end_turn" })),
        ],
    );
    assert!(events.contains(&Event::TitleChanged {
        title: "Greeting".into()
    }));
    assert!(d.poll_transmit().is_empty());
}

#[test]
fn a_full_turn_with_a_permission_prompt() {
    let mut d = ready_copilot();
    let prompt = one(&d.command(Command::prompt("fix the build")).expect("prompt"));
    assert_eq!(prompt["method"], "session/prompt");
    assert_eq!(prompt["params"]["sessionId"], "s1");
    assert_eq!(
        prompt["params"]["prompt"][0],
        json!({ "type": "text", "text": "fix the build" })
    );

    let events = feed(
        &mut d,
        &[
            update("s1", text_chunk("agent_thought_chunk", "Looking")),
            update("s1", text_chunk("agent_message_chunk", "I'll run ")),
            update("s1", text_chunk("agent_message_chunk", "cargo.")),
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "cargo build",
                        "kind": "execute", "status": "pending", "rawInput": { "command": "cargo build" } }),
            ),
            json!({ "jsonrpc": "2.0", "id": 7, "method": "session/request_permission", "params": {
                "sessionId": "s1",
                "toolCall": { "toolCallId": "t1", "title": "cargo build" },
                "options": [
                    { "optionId": "allow-once", "name": "Allow", "kind": "allow_once" },
                    { "optionId": "reject-once", "name": "Reject", "kind": "reject_once" } ] } }),
        ],
    );
    assert_eq!(
        states(&events),
        [
            working(),
            RunState::Blocked {
                kind: BlockKind::Permission
            }
        ]
    );
    let Some(Event::StateChanged(s)) = events.iter().find(|e| matches!(e, Event::StateChanged(_))) else {
        unreachable!()
    };
    assert_eq!(s.source, StateSource::Native);
    assert_eq!(s.observed_at_ms, 0);

    let kinds: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::ItemStarted { id, kind, .. } => Some((id.as_str(), *kind)),
            _ => None,
        })
        .collect();
    assert_eq!(
        kinds,
        [
            ("item-1", ItemKind::Reasoning),
            ("item-2", ItemKind::AgentMessage),
            ("t1", ItemKind::CommandExecution)
        ]
    );
    assert!(events.contains(&Event::ItemDelta {
        id: "item-2".into(),
        text: "cargo.".into()
    }));
    assert!(events.iter().any(
        |e| matches!(e, Event::ItemCompleted { id, status: ItemStatus::Completed, .. } if id == "item-2")
    ));
    assert!(events.iter().any(|e| matches!(e, Event::PermissionRequested {
        request_id, title, options, kind: BlockKind::Permission, item_id,
        detail: Some(crate::item::ItemDetail::Command { .. }), ..
    } if request_id == "7" && title == "cargo build" && item_id.is_some() && options == &vec![
            PermissionOption::new("allow-once", "Allow").with_kind(PermissionOptionKind::AllowOnce),
            PermissionOption::new("reject-once", "Reject").with_kind(PermissionOptionKind::RejectOnce),
        ])));

    // The answer echoes the agent's numeric id.
    let answer = one(&d
        .command(Command::AnswerPermission {
            request_id: "7".into(),
            option_id: "allow-once".into(),
        })
        .expect("answer"));
    assert_eq!(
        answer,
        json!({ "jsonrpc": "2.0", "id": 7, "result": { "outcome": { "outcome": "selected", "optionId": "allow-once" } } })
    );
    assert!(matches!(
        d.command(Command::AnswerPermission {
            request_id: "7".into(),
            option_id: "allow-once".into()
        }),
        Err(DriverError::UnknownRequest(_))
    ));

    let events = feed(
        &mut d,
        &[
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "in_progress" }),
            ),
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed",
                        "content": [{ "type": "content", "content": { "type": "text", "text": "ok" } }] }),
            ),
            update("s1", text_chunk("agent_message_chunk", "Fixed.")),
            update(
                "s1",
                json!({ "sessionUpdate": "usage_update", "used": 53000, "size": 200000,
                                 "cost": { "amount": 0.12, "currency": "USD" } }),
            ),
            result(
                prompt["id"].clone(),
                json!({ "stopReason": "end_turn", "usage": { "totalTokens": 1500, "inputTokens": 1200,
                        "outputTokens": 300, "cachedReadTokens": 1000 } }),
            ),
        ],
    );
    assert_eq!(states(&events), [working(), RunState::Done]);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ItemUpdated { id, native, .. }
        if id == "t1" && native == &json!({ "toolCallId": "t1", "status": "in_progress" })))
    );
    assert!(
        matches!(&events[2], Event::ItemCompleted { id, status: ItemStatus::Completed, native, .. }
        if id == "t1" && native["status"] == "completed")
    );
    assert!(events.contains(&Event::Usage(Usage {
        context_used: Some(53_000),
        context_window: Some(200_000),
        cost_usd: Some(0.12),
        ..Usage::default()
    })));
    assert!(events.contains(&Event::Usage(Usage {
        input_tokens: Some(1200),
        output_tokens: Some(300),
        cache_read_tokens: Some(1000),
        ..Usage::default()
    })));
    assert_eq!(events.last(), Some(&Event::TurnCompleted));
}

#[test]
fn prompts_are_echoed_once() {
    let mut d = ready_copilot();
    assert!(d.take_events().is_empty());
    let prompt = one(&d.command(Command::prompt("fix the build")).expect("prompt"));
    assert_eq!(
        d.take_events(),
        [
            Event::ItemStarted {
                id: "prompt-1".into(),
                kind: ItemKind::UserMessage,
                parent: None,
                detail: ItemDetail::Text,
                started_at_ms: None,
                native: Value::Null,
            },
            Event::ItemDelta {
                id: "prompt-1".into(),
                text: "fix the build".into(),
            },
            Event::ItemCompleted {
                id: "prompt-1".into(),
                status: ItemStatus::Completed,
                detail: ItemDetail::Text,
                completed_at_ms: None,
                native: Value::Null,
            },
        ]
    );
    assert!(d.take_events().is_empty());

    // An agent that repeats the prompt during the turn isn't shown twice.
    let events = feed(
        &mut d,
        &[
            update("s1", text_chunk("user_message_chunk", "fix the build")),
            update("s1", text_chunk("agent_message_chunk", "Done.")),
            result(prompt["id"].clone(), json!({ "stopReason": "end_turn" })),
        ],
    );
    let users = |events: &[Event]| {
        events
            .iter()
            .filter(|e| {
                matches!(
                    e,
                    Event::ItemStarted {
                        kind: ItemKind::UserMessage,
                        ..
                    }
                )
            })
            .count()
    };
    assert_eq!(users(&events), 0);

    // Another client's prompt, once this client's turn is over, is.
    let events = feed(
        &mut d,
        &[update("s1", text_chunk("user_message_chunk", "and the docs"))],
    );
    assert_eq!(users(&events), 1);

    // Slash commands ride on prompts but aren't the user's words.
    d.command(Command::Compact { hint: None }).expect("compact");
    assert!(d.take_events().is_empty());
}

/// The user messages in `events`, as `(id, text)`.
fn prompts(events: &[Event]) -> Vec<(String, String)> {
    let ids: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::ItemStarted {
                id,
                kind: ItemKind::UserMessage,
                ..
            } => Some(id.clone()),
            _ => None,
        })
        .collect();
    ids.into_iter()
        .map(|id| {
            let text = events
                .iter()
                .filter_map(|e| match e {
                    Event::ItemDelta { id: i, text } if *i == id => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            (id, text)
        })
        .collect()
}

/// Copilot's `events.jsonl` lines for these prompts, with other events between.
fn copilot_history(texts: &[&str]) -> String {
    texts
        .iter()
        .flat_map(|t| {
            [
                json!({ "type": "user.message", "data": { "content": t, "transformedContent": format!("<x/>{t}") } }),
                json!({ "type": "assistant.turn_start", "data": {} }),
            ]
        })
        .map(|v| format!("{v}\n"))
        .collect()
}

#[test]
fn a_late_client_takes_prompts_from_copilots_history() {
    let mut d = driver(Harness::Copilot, Start::Attach);
    assert!(
        d.history_script("s1")
            .expect("copilot")
            .contains("session-state/s1/events.jsonl")
    );
    assert!(d.history_script("s1; rm -rf ~").is_none());
    assert!(
        driver(Harness::Cursor, Start::Attach)
            .history_script("s1")
            .is_none()
    );

    // The session was resumed: `session/load` replayed two prompts, then
    // two live turns ran, the second one this client didn't see the end of.
    d.on_history(&copilot_history(&["one", "two", "three", "four"]));
    let events = feed(
        &mut d,
        &[
            result("desk-0", init_result(json!({ "loadSession": true }))),
            update("s1", text_chunk("user_message_chunk", "one")),
            update("s1", text_chunk("agent_message_chunk", "1")),
            update("s1", text_chunk("user_message_chunk", "two")),
            update("s1", text_chunk("agent_message_chunk", "2")),
            result("desk-1", copilot_session("s1")),
            update("s1", text_chunk("agent_thought_chunk", "hm")),
            update("s1", text_chunk("agent_message_chunk", "3")),
            result("desk-2", json!({ "stopReason": "end_turn" })),
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "ls", "kind": "execute" }),
            ),
        ],
    );
    assert_eq!(
        prompts(&events),
        [
            ("item-1".into(), "one".into()),
            ("item-3".into(), "two".into()),
            ("history-2".into(), "three".into()),
            ("history-3".into(), "four".into()),
        ]
    );
    // Each prompt comes before its turn's first item.
    let started: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::ItemStarted { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        started,
        [
            "item-1",
            "item-2",
            "item-3",
            "item-4",
            "history-2",
            "item-5",
            "item-6",
            "history-3",
            "t1"
        ]
    );

    // This client's own prompt is echoed and takes the next slot.
    feed(&mut d, &[result("desk-3", json!({ "stopReason": "end_turn" }))]);
    d.command(Command::prompt("five")).expect("prompt");
    assert_eq!(prompts(&d.take_events()), [("prompt-1".into(), "five".into())]);
    d.on_history(&copilot_history(&["one", "two", "three", "four", "five", "six"]));
    let events = feed(
        &mut d,
        &[
            update("s1", text_chunk("agent_message_chunk", "5")),
            result("phone-0", json!({ "stopReason": "end_turn" })),
            update("s1", text_chunk("agent_message_chunk", "6")),
        ],
    );
    assert_eq!(prompts(&events), [("history-5".into(), "six".into())]);
}

#[test]
fn split_reads_give_the_same_events() {
    let msgs = [
        update("s1", text_chunk("agent_message_chunk", "héllo ✓")),
        update(
            "s1",
            json!({ "sessionUpdate": "plan", "entries": [
                { "content": "Read the code", "priority": "high", "status": "in_progress" },
                { "content": "Fix it", "priority": "low", "status": "pending" } ] }),
        ),
        result("acc-1", json!({ "stopReason": "end_turn" })),
    ];
    let mut whole = ready_copilot();
    whole.command(Command::prompt("x")).expect("prompt");
    let expected = feed(&mut whole, &msgs);

    let mut bytes = Vec::new();
    for m in &msgs {
        bytes.extend(serde_json::to_vec(m).expect("json"));
        bytes.push(b'\n');
    }
    for size in [1, 2, 7, 64] {
        let mut d = ready_copilot();
        d.command(Command::prompt("x")).expect("prompt");
        let got: Vec<_> = bytes.chunks(size).flat_map(|c| d.on_output(c)).collect();
        assert_eq!(got, expected, "chunk size {size}");
    }
    assert!(expected.contains(&Event::Plan(Plan {
        entries: vec![
            PlanEntry {
                content: "Read the code".into(),
                status: PlanStatus::InProgress,
                priority: Some(PlanPriority::High),
                ..PlanEntry::default()
            },
            PlanEntry {
                content: "Fix it".into(),
                status: PlanStatus::Pending,
                priority: Some(PlanPriority::Low),
                ..PlanEntry::default()
            },
        ],
        ..Plan::default()
    })));
}

#[test]
fn plan_operations_key_plans_by_id() {
    let mut d = ready_copilot();
    let plans = |events: Vec<Event>| -> Vec<Event> {
        events
            .into_iter()
            .filter(|e| {
                matches!(
                    e,
                    Event::Plan(_) | Event::PlanRemoved { .. } | Event::Native { .. }
                )
            })
            .collect()
    };
    let events = plans(feed(
        &mut d,
        &[
            update(
                "s1",
                json!({ "sessionUpdate": "plan_update", "plan": { "type": "items", "planId": "p1",
                    "entries": [{ "content": "Read", "priority": "high", "status": "completed" }] } }),
            ),
            // The same id switches to Markdown: it replaces the checklist.
            update(
                "s1",
                json!({ "sessionUpdate": "plan_update", "plan": { "type": "markdown", "planId": "p1",
                    "content": "## Steps\n- [ ] Fix", "path": "/w/PLAN.md" } }),
            ),
            update("s1", json!({ "sessionUpdate": "plan_removed", "planId": "p1" })),
            // Unknown and already removed ids are ignored.
            update("s1", json!({ "sessionUpdate": "plan_removed", "planId": "p1" })),
            update("s1", json!({ "sessionUpdate": "plan_removed", "planId": "nope" })),
        ],
    ));
    assert_eq!(
        events,
        [
            Event::Plan(Plan {
                id: Some("p1".into()),
                entries: vec![PlanEntry {
                    content: "Read".into(),
                    status: PlanStatus::Completed,
                    priority: Some(PlanPriority::High),
                    ..PlanEntry::new("", PlanStatus::Pending)
                }],
                ..Plan::default()
            }),
            Event::Plan(Plan {
                id: Some("p1".into()),
                markdown: Some("## Steps\n- [ ] Fix".into()),
                path: Some("/w/PLAN.md".into()),
                ..Plan::default()
            }),
            Event::PlanRemoved { id: "p1".into() },
        ]
    );
}

#[test]
fn plan_updates_of_unknown_types_stay_native() {
    let mut d = ready_copilot();
    let events = feed(
        &mut d,
        &[update(
            "s1",
            json!({ "sessionUpdate": "plan_update", "plan": { "type": "diagram", "planId": "p1" } }),
        )],
    );
    assert!(events.iter().all(|e| !matches!(e, Event::Plan(_))));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Native { kind, .. } if kind == "plan_update"))
    );
}

#[test]
fn resume_loads_and_replays_history_quietly() {
    let mut d = driver(
        Harness::Cursor,
        Start::Resume {
            session_id: "s9".into(),
        },
    );
    d.handshake();
    feed(
        &mut d,
        &[result("acc-0", init_result(json!({ "loadSession": true })))],
    );
    let load = one(&d.poll_transmit());
    assert_eq!(load["method"], "session/load");
    assert_eq!(load["params"]["sessionId"], "s9");

    let events = feed(
        &mut d,
        &[
            update("s9", text_chunk("user_message_chunk", "hi")),
            update("s9", text_chunk("agent_message_chunk", "hello")),
            result(
                "acc-1",
                json!({ "modes": { "currentModeId": "agent",
                "availableModes": [{ "id": "agent", "name": "Agent" }, { "id": "plan", "name": "Plan" }] } }),
            ),
        ],
    );
    assert_eq!(states(&events), [RunState::Idle], "replay is not live work");
    assert!(events.contains(&Event::ItemDelta {
        id: "item-1".into(),
        text: "hi".into()
    }));
    assert!(events.contains(&Event::SessionStarted {
        harness: Harness::Cursor,
        native_id: "s9".into(),
        model: None,
    }));

    // Cursor: modes over legacy set_mode, model only at spawn.
    let set = one(&d
        .command(Command::SetOption {
            id: OptionId::Mode,
            value: "plan".into(),
        })
        .expect("mode"));
    assert_eq!(set["method"], "session/set_mode");
    assert_eq!(set["params"]["modeId"], "plan");
    let events = feed(&mut d, &[result(set["id"].clone(), json!({}))]);
    assert_eq!(events, [Event::OptionsChanged]);
    let mode = d.options().iter().find(|o| o.id == OptionId::Mode).expect("mode");
    assert_eq!(mode.current.as_deref(), Some("plan"));

    let bytes = d
        .command(Command::SetOption {
            id: OptionId::Model,
            value: "composer-2".into(),
        })
        .expect("model");
    assert!(bytes.is_empty(), "Cursor can't switch models live");
    let model = d
        .options()
        .iter()
        .find(|o| o.id == OptionId::Model)
        .expect("model");
    assert_eq!(
        (model.apply, model.current.as_deref()),
        (Apply::Restart, Some("composer-2"))
    );
    assert_eq!(
        d.launch(Some("s9")).args,
        ["--model", "composer-2", "--trust", "acp"]
    );
}

#[test]
fn resume_falls_back_to_session_resume_or_fails() {
    let mut d = driver(
        Harness::Opencode,
        Start::Resume {
            session_id: "s2".into(),
        },
    );
    d.handshake();
    feed(
        &mut d,
        &[result(
            "acc-0",
            init_result(json!({ "sessionCapabilities": { "resume": {} } })),
        )],
    );
    assert_eq!(one(&d.poll_transmit())["method"], "session/resume");

    let mut d = driver(
        Harness::Opencode,
        Start::Resume {
            session_id: "s2".into(),
        },
    );
    d.handshake();
    let events = feed(&mut d, &[result("acc-0", init_result(json!({})))]);
    assert_eq!(states(&events), [RunState::Error]);
    assert!(d.poll_transmit().is_empty());
}

#[test]
fn version_mismatch_is_an_error() {
    let mut d = driver(Harness::Copilot, Start::New);
    d.handshake();
    let events = feed(&mut d, &[result("acc-0", json!({ "protocolVersion": 2 }))]);
    let Some(Event::StateChanged(s)) = events.first() else {
        unreachable!()
    };
    assert_eq!(s.state, RunState::Error);
    assert!(s.message.as_deref().is_some_and(|m| m.contains("version 2")));
    assert!(matches!(d.command(Command::New), Err(DriverError::NotStarted)));
}

#[test]
fn auth_required_blocks_until_authenticated() {
    let mut d = driver(Harness::Copilot, Start::New);
    d.handshake();
    feed(&mut d, &[result("acc-0", init_result(json!({})))]);
    let new = one(&d.poll_transmit());
    let events = feed(
        &mut d,
        &[
            json!({ "jsonrpc": "2.0", "id": new["id"], "error": { "code": -32000, "message": "Authentication required" } }),
        ],
    );
    let Some(Event::StateChanged(s)) = events.first() else {
        unreachable!()
    };
    assert_eq!(
        s.state,
        RunState::Blocked {
            kind: BlockKind::Auth
        }
    );
    assert_eq!(
        s.message.as_deref(),
        Some("Authentication required (methods: copilot-login)")
    );

    assert_eq!(
        events.get(1),
        Some(&Event::AuthRequired {
            message: "Authentication required".into(),
            methods: vec![AuthMethod {
                id: "copilot-login".into(),
                name: "Log in with Copilot".into(),
                description: None,
                terminal: None,
            }],
        })
    );

    assert!(matches!(
        d.command(Command::Authenticate {
            method_id: "nope".into()
        }),
        Err(DriverError::InvalidOption(_))
    ));
    let auth = one(&d
        .command(Command::Authenticate {
            method_id: "copilot-login".into(),
        })
        .expect("authenticate"));
    assert_eq!(auth["method"], "authenticate");
    assert_eq!(auth["params"]["methodId"], "copilot-login");
    feed(&mut d, &[result(auth["id"].clone(), json!({}))]);
    assert_eq!(one(&d.poll_transmit())["method"], "session/new");
}

#[test]
fn failed_authenticate_waits_for_another_try() {
    let mut d = driver(Harness::Copilot, Start::New);
    d.handshake();
    feed(&mut d, &[result("acc-0", init_result(json!({})))]);
    let new = one(&d.poll_transmit());
    feed(
        &mut d,
        &[
            json!({ "jsonrpc": "2.0", "id": new["id"], "error": { "code": -32000, "message": "Authentication required" } }),
        ],
    );
    let auth = one(&d.authenticate("copilot-login"));
    let events = feed(
        &mut d,
        &[
            json!({ "jsonrpc": "2.0", "id": auth["id"], "error": { "code": -32603, "message": "login cancelled" } }),
        ],
    );
    assert_eq!(
        states(&events),
        [RunState::Blocked {
            kind: BlockKind::Auth
        }]
    );
    assert!(events.iter().any(|e| matches!(e,
        Event::AuthRequired { message, methods } if message.contains("login cancelled") && methods.len() == 1)));
    assert!(d.poll_transmit().is_empty());

    let auth = one(&d.authenticate("copilot-login"));
    feed(&mut d, &[result(auth["id"].clone(), json!({}))]);
    assert_eq!(one(&d.poll_transmit())["method"], "session/new");
}

#[test]
fn auth_methods_carry_terminal_hints() {
    let mut d = driver(Harness::Copilot, Start::New);
    d.handshake();
    let mut init = init_result(json!({}));
    init["authMethods"] = json!([{
        "id": "copilot-login", "name": "Log in with Copilot CLI",
        "description": "Run `copilot login` in the terminal",
        "_meta": { "terminal-auth": {
            "command": "/usr/bin/copilot", "args": ["login"],
            "env": { "NO_COLOR": "1" }, "label": "Copilot Login" } }
    }]);
    feed(&mut d, &[result("acc-0", init)]);
    let m = &d.auth_methods()[0];
    assert_eq!(
        m.description.as_deref(),
        Some("Run `copilot login` in the terminal")
    );
    let t = m.terminal.as_ref().expect("terminal");
    assert_eq!(t.command, "/usr/bin/copilot");
    assert_eq!(t.args, ["login"]);
    assert_eq!(t.env.get("NO_COLOR").map(String::as_str), Some("1"));
    assert_eq!(t.label.as_deref(), Some("Copilot Login"));
}

#[test]
fn snapshot_with_paired_auth_methods_still_restores() {
    let mut d = ready_copilot();
    d.command(Command::Refresh).expect("refresh");
    let mut v: Value = serde_json::to_value(&d).expect("serialize");
    v["auth_methods"] = json!([["copilot-login", "Log in with Copilot"]]);
    let d: AcpDriver = serde_json::from_value(v).expect("old snapshot");
    assert_eq!(d.auth_methods()[0].id, "copilot-login");
    assert_eq!(d.auth_methods()[0].name, "Log in with Copilot");
}

#[test]
fn interrupt_cancels_open_permission_requests() {
    let mut d = ready_copilot();
    d.command(Command::prompt("go")).expect("prompt");
    feed(
        &mut d,
        &[
            json!({ "jsonrpc": "2.0", "id": "p1", "method": "session/request_permission", "params": {
            "sessionId": "s1", "toolCall": { "toolCallId": "t9", "title": "rm -rf build", "kind": "execute" },
            "options": [{ "optionId": "allow-once", "name": "Allow", "kind": "allow_once" }] } }),
        ],
    );
    let msgs = sent(&d.command(Command::Interrupt).expect("interrupt"));
    assert_eq!(
        msgs[0],
        json!({ "jsonrpc": "2.0", "id": "p1", "result": { "outcome": { "outcome": "cancelled" } } })
    );
    assert_eq!(
        msgs[1],
        json!({ "jsonrpc": "2.0", "method": "session/cancel", "params": { "sessionId": "s1" } })
    );

    let events = feed(&mut d, &[result("acc-2", json!({ "stopReason": "cancelled" }))]);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ItemCompleted { id, .. } if id == "t9"))
    );
    assert_eq!(states(&events), [RunState::Idle]);
}

#[test]
fn unserved_agent_requests_get_an_error_reply() {
    let mut d = ready_copilot();
    let events = feed(
        &mut d,
        &[json!({ "jsonrpc": "2.0", "id": 3, "method": "fs/read_text_file",
                  "params": { "sessionId": "s1", "path": "/etc/passwd" } })],
    );
    assert!(matches!(&events[0], Event::Native { kind, .. } if kind == "fs/read_text_file"));
    let reply = one(&d.poll_transmit());
    assert_eq!(reply["id"], 3);
    assert_eq!(reply["error"]["code"], -32601);
}

#[test]
fn options_route_to_config_options() {
    let mut d = ready_copilot();
    let set = one(&d
        .command(Command::SetOption {
            id: OptionId::Permission,
            value: "true".into(),
        })
        .expect("set"));
    assert_eq!(set["method"], "session/set_config_option");
    assert_eq!(
        set["params"],
        json!({ "sessionId": "s1", "configId": "allow_all", "type": "boolean", "value": true })
    );
    let mut after = copilot_session("s1");
    after["configOptions"][2]["currentValue"] = json!(true);
    let events = feed(
        &mut d,
        &[result(
            set["id"].clone(),
            json!({ "configOptions": after["configOptions"] }),
        )],
    );
    assert_eq!(events, [Event::OptionsChanged]);
    let perm = d
        .options()
        .iter()
        .find(|o| o.id == OptionId::Permission)
        .expect("perm");
    assert_eq!(perm.current.as_deref(), Some("true"));

    // Agent-pushed changes land the same way.
    let mut pushed = copilot_session("s1");
    pushed["configOptions"][1]["currentValue"] = json!("claude-sonnet-5");
    feed(
        &mut d,
        &[update(
            "s1",
            json!({ "sessionUpdate": "config_option_update", "configOptions": pushed["configOptions"] }),
        )],
    );
    let model = d
        .options()
        .iter()
        .find(|o| o.id == OptionId::Model)
        .expect("model");
    assert_eq!(model.current.as_deref(), Some("claude-sonnet-5"));

    // A rejected change is reported, not fatal.
    let set = one(&d
        .command(Command::SetOption {
            id: OptionId::Model,
            value: "nope".into(),
        })
        .expect("set"));
    let events = feed(
        &mut d,
        &[json!({ "jsonrpc": "2.0", "id": set["id"], "error": { "code": -32602, "message": "bad model" } })],
    );
    assert_eq!(
        events[0],
        Event::Notice {
            message: "Couldn't change the setting: bad model".into()
        }
    );
    assert!(matches!(
        d.command(Command::SetOption {
            id: OptionId::Effort,
            value: "high".into()
        }),
        Err(DriverError::Unsupported { .. })
    ));
    assert_eq!(
        one(&d.set_config("_agent", "reviewer").expect("set"))["params"]["configId"],
        "_agent"
    );
}

#[test]
fn canonical_commands_use_advertised_slash_commands() {
    let mut d = ready_copilot();
    let c = one(&d
        .command(Command::Compact {
            hint: Some("keep the API notes".into()),
        })
        .expect("compact"));
    assert_eq!(c["params"]["prompt"][0]["text"], "/compact keep the API notes");
    let r = one(&d
        .command(Command::Rename {
            name: "build fix".into(),
        })
        .expect("rename"));
    assert_eq!(r["params"]["prompt"][0]["text"], "/rename build fix");
    assert!(matches!(
        d.command(Command::Shell { command: "ls".into() }),
        Err(DriverError::Unsupported { .. })
    ));
    assert!(matches!(
        d.command(Command::Fork),
        Err(DriverError::Unsupported { .. })
    ));

    // Without the agent advertising it, there's nothing to send...
    let mut bare = driver(Harness::Opencode, Start::Attach);
    feed(&mut bare, &[update("s1", text_chunk("agent_message_chunk", "x"))]);
    assert!(matches!(
        bare.command(Command::Review),
        Err(DriverError::Unsupported { .. })
    ));
    // ...except opencode's unlisted /compact.
    let c = one(&bare.command(Command::Compact { hint: None }).expect("compact"));
    assert_eq!(c["params"]["prompt"][0]["text"], "/compact");
}

#[test]
fn prompts_sent_before_the_session_opens_are_queued_not_dropped() {
    let mut d = driver(Harness::Copilot, Start::New);
    let init = one(&d.handshake());

    // A prompt sent while still handshaking is held, not an error.
    let bytes = d.command(Command::prompt("hello")).expect("queued");
    assert!(bytes.is_empty());
    assert!(d.take_events().is_empty());

    feed(
        &mut d,
        &[result(
            init["id"].clone(),
            init_result(json!({ "loadSession": true })),
        )],
    );
    let new = one(&d.poll_transmit());

    // A second prompt sent while `session/new` is still outstanding queues too.
    let bytes = d.command(Command::prompt("world")).expect("queued");
    assert!(bytes.is_empty());
    assert!(d.take_events().is_empty());

    let events = feed(&mut d, &[result(new["id"].clone(), copilot_session("s1"))]);
    assert!(events.contains(&Event::SessionStarted {
        harness: Harness::Copilot,
        native_id: "s1".into(),
        model: Some("gpt-5.4".into()),
    }));

    // Both queued prompts went out, in order, once the session opened.
    let sent = sent(&d.poll_transmit());
    let prompts: Vec<_> = sent
        .into_iter()
        .filter(|m| m["method"] == "session/prompt")
        .collect();
    assert_eq!(prompts.len(), 2);
    assert_eq!(prompts[0]["params"]["sessionId"], "s1");
    assert_eq!(prompts[0]["params"]["prompt"][0]["text"], "hello");
    assert_eq!(prompts[1]["params"]["prompt"][0]["text"], "world");

    // Each was echoed as its own user-message item.
    let texts: Vec<_> = d
        .take_events()
        .into_iter()
        .filter_map(|e| match e {
            Event::ItemDelta { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(texts, ["hello", "world"]);
}

#[test]
fn new_session_switches_and_drops_stale_updates() {
    let mut d = ready_copilot();
    let new = one(&d.command(Command::New).expect("new"));
    assert_eq!(new["method"], "session/new");
    let events = feed(
        &mut d,
        &[
            update(
                "s2",
                json!({ "sessionUpdate": "available_commands_update", "availableCommands": [] }),
            ),
            update("s1", text_chunk("agent_message_chunk", "late")),
            result(new["id"].clone(), copilot_session("s2")),
            update("s1", text_chunk("agent_message_chunk", "stale")),
        ],
    );
    assert_eq!(d.session_id(), Some("s2"));
    assert!(events.contains(&Event::CommandsChanged), "early update replayed");
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::ItemDelta { text, .. } if text == "stale"))
    );
    assert!(d.commands().iter().all(|c| c.source == CommandSource::Acc));
}

#[test]
fn attach_follows_another_clients_session() {
    let mut cfg = AcpConfig::new("/home/v/proj", Start::Attach);
    cfg.client_tag = "phone-3f2a".into();
    let mut d = AcpDriver::new(Harness::Copilot, cfg);
    assert!(d.handshake().is_empty());

    // The log as the desktop client left it.
    let events = feed(
        &mut d,
        &[
            result(
                "desk-0",
                init_result(json!({ "sessionCapabilities": { "fork": {} } })),
            ),
            result("desk-1", copilot_session("s1")),
            update("s1", text_chunk("agent_message_chunk", "working on it")),
        ],
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::SessionStarted { native_id, .. } if native_id == "s1"))
    );
    assert_eq!(states(&events), [RunState::Idle, working()]);
    assert!(d.commands().iter().any(|c| c.name == "fork"));

    // The desktop answers a permission prompt; progress clears the block here too.
    let events = feed(
        &mut d,
        &[
            json!({ "jsonrpc": "2.0", "id": 4, "method": "session/request_permission", "params": {
                "sessionId": "s1", "toolCall": { "toolCallId": "t1", "title": "edit" }, "options": [] } }),
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed" }),
            ),
            result("desk-2", json!({ "stopReason": "end_turn" })),
        ],
    );
    assert_eq!(
        states(&events),
        [
            RunState::Blocked {
                kind: BlockKind::Permission
            },
            working(),
            RunState::Done
        ]
    );
    assert_eq!(events.last(), Some(&Event::TurnCompleted));

    let p = one(&d.command(Command::prompt("next")).expect("prompt"));
    assert_eq!(p["id"], "phone-3f2a-0-prompt");
}

#[test]
fn garbage_is_kept_not_fatal() {
    let mut d = ready_copilot();
    let events = d.on_output(b"not json\n[1,2]\n\xff\xfe\n");
    assert_eq!(events.len(), 3);
    assert!(events.iter().all(|e| matches!(e, Event::Unrecognized { .. })));
    let events = feed(
        &mut d,
        &[update("s1", text_chunk("agent_message_chunk", "still fine"))],
    );
    assert!(events.contains(&Event::ItemDelta {
        id: "item-1".into(),
        text: "still fine".into()
    }));
}

#[test]
fn launch_specs() {
    assert_eq!(
        launch_spec(Harness::Cursor, None, None, None).args,
        ["--trust", "acp"]
    );
    assert_eq!(
        launch_spec(Harness::Cursor, None, Some("yolo"), None).args,
        ["--yolo", "acp"]
    );
    assert_eq!(
        launch_spec(Harness::Cursor, Some("gpt-5"), Some("auto-review"), None).args,
        ["--model", "gpt-5", "--auto-review", "--trust", "acp"]
    );
    assert_eq!(
        launch_spec(Harness::Copilot, Some("gpt-5.4"), None, None).args,
        ["--acp", "--model", "gpt-5.4"]
    );
    assert_eq!(
        launch_spec(Harness::Copilot, Some("gpt-5.4"), None, Some("reviewer")).args,
        ["--acp", "--model", "gpt-5.4", "--agent", "reviewer"]
    );
    // Only Copilot takes a persona at spawn.
    assert_eq!(
        launch_spec(Harness::Cursor, None, None, Some("x")).args,
        ["--trust", "acp"]
    );
    let oc = launch_spec(Harness::Opencode, Some("ignored"), Some("auto"), None);
    assert_eq!(
        (oc.program.as_str(), oc.args.as_slice()),
        ("opencode", ["acp".to_owned()].as_slice())
    );
    assert_eq!(oc.protocol, crate::harness::Protocol::Acp);
}

#[test]
fn invoke_notice_and_resolved_permissions() {
    let mut d = ready_copilot();
    let r = one(&d
        .command(Command::Invoke {
            name: "/review".into(),
            args: "main".into(),
        })
        .expect("invoke"));
    assert_eq!(r["params"]["prompt"][0]["text"], "/review main");
    assert_eq!(
        one(&d
            .command(Command::Invoke {
                name: "interrupt".into(),
                args: String::new()
            })
            .expect("interrupt"))["method"],
        "session/cancel"
    );
    assert!(matches!(
        d.command(Command::Invoke {
            name: "nope".into(),
            args: String::new()
        }),
        Err(DriverError::InvalidOption(_))
    ));
    assert_eq!(d.command(Command::Refresh).expect("refresh"), Vec::<u8>::new());

    let events = feed(
        &mut d,
        &[
            update(
                "s1",
                json!({ "sessionUpdate": "notice", "severity": "warning", "title": "Rate limited" }),
            ),
            json!({ "jsonrpc": "2.0", "id": 9, "method": "session/request_permission", "params": {
                "sessionId": "s1", "toolCall": { "toolCallId": "t2", "title": "edit" },
                "options": [{ "optionId": "allow_once", "name": "Allow", "kind": "allow_once" }] } }),
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t2", "status": "in_progress" }),
            ),
        ],
    );
    assert_eq!(
        events[0],
        Event::Notice {
            message: "Rate limited".into()
        }
    );
    assert!(events.contains(&Event::PermissionResolved {
        request_id: "9".into()
    }));
    assert!(matches!(
        d.command(Command::AnswerPermission {
            request_id: "9".into(),
            option_id: "allow_once".into()
        }),
        Err(DriverError::UnknownRequest(_))
    ));
}

#[test]
fn option_pickers_set_config_options() {
    let mut d = ready_copilot();
    let mode = d
        .commands()
        .iter()
        .find(|c| c.name == "mode")
        .expect("mode picker");
    assert_eq!(mode.input, CommandInput::Option { id: OptionId::Mode });
    let set = one(&d
        .command(Command::Invoke {
            name: "mode".into(),
            args: "plan".into(),
        })
        .expect("mode"));
    assert_eq!(set["method"], "session/set_config_option");
    assert_eq!(set["params"]["value"], "plan");
    assert!(matches!(
        d.command(Command::Invoke {
            name: "model".into(),
            args: String::new(),
        }),
        Err(DriverError::MissingArgument(_))
    ));
    // No effort option, no effort picker.
    assert!(!d.commands().iter().any(|c| c.name == "effort"));
}

#[test]
fn opencode_lists_its_unadvertised_compact() {
    let mut d = driver(Harness::Opencode, Start::Attach);
    feed(&mut d, &[update("s1", text_chunk("agent_message_chunk", "x"))]);
    assert!(d.commands().iter().any(|c| c.name == "compact"));
    let c = one(&d
        .command(Command::Invoke {
            name: "compact".into(),
            args: "keep notes".into(),
        })
        .expect("compact"));
    assert_eq!(c["params"]["prompt"][0]["text"], "/compact keep notes");
}

#[test]
fn images_need_the_agents_prompt_capability() {
    let png = Attachment::from_bytes("image/png", b"PNG");
    let with_image = || Command::Prompt {
        text: String::new(),
        attachments: vec![png.clone()],
        synthetic: false,
    };
    // `ready_copilot` advertises no promptCapabilities.
    let mut d = ready_copilot();
    assert!(matches!(
        d.command(with_image()),
        Err(DriverError::Unsupported { .. })
    ));

    let mut d = driver(Harness::Copilot, Start::New);
    let init = one(&d.handshake());
    feed(
        &mut d,
        &[result(
            init["id"].clone(),
            init_result(
                json!({ "loadSession": true, "promptCapabilities": { "image": true, "audio": false } }),
            ),
        )],
    );
    let new = one(&d.poll_transmit());
    feed(&mut d, &[result(new["id"].clone(), copilot_session("s1"))]);
    d.take_events();
    let prompt = one(&d.command(with_image()).expect("prompt"));
    assert_eq!(
        prompt["params"]["prompt"],
        json!([{ "type": "image", "mimeType": "image/png", "data": "UE5H" }])
    );
    let events = d.take_events();
    assert_eq!(prompts(&events), [("prompt-1".to_owned(), "[image]".to_owned())]);
    // The echo carries a ref to the image, not the bytes.
    assert_eq!(
        crate::image::refs_of(started_native(&events, "prompt-1")),
        [crate::image::ImageRef::of_bytes(Some("image/png"), b"PNG")]
    );

    let both = one(&d
        .command(Command::Prompt {
            text: "and this".into(),
            attachments: vec![png.clone()],
            synthetic: false,
        })
        .expect("prompt"));
    assert_eq!(
        both["params"]["prompt"][0],
        json!({ "type": "text", "text": "and this" })
    );
    assert_eq!(both["params"]["prompt"][1]["type"], "image");
}

/// An opencode 2.2-like agent with a session open, given its capabilities.
fn ready_opencode(caps: Value) -> AcpDriver {
    let mut d = driver(Harness::Opencode, Start::New);
    let init = one(&d.handshake());
    feed(&mut d, &[result(init["id"].clone(), init_result(caps))]);
    let new = one(&d.poll_transmit());
    feed(
        &mut d,
        &[result(new["id"].clone(), opencode_session("s1", "mock/mock-1"))],
    );
    let _ = d.poll_transmit();
    d
}

#[test]
fn handshake_asks_for_compaction_updates_forms_and_plans() {
    let mut d = driver(Harness::Opencode, Start::New);
    let caps = one(&d.handshake())["params"]["clientCapabilities"].clone();
    assert_eq!(caps["session"]["compaction"], json!({}));
    assert_eq!(caps["elicitation"], json!({ "form": {} }));
    assert_eq!(caps["plan"], json!({}));
}

#[test]
fn withdrawn_requests_are_resolved() {
    let mut d = ready_opencode(json!({}));
    d.command(Command::prompt("go")).expect("prompt");
    feed(
        &mut d,
        &[
            json!({ "jsonrpc": "2.0", "id": 4, "method": "session/request_permission", "params": {
            "sessionId": "s1", "toolCall": { "toolCallId": "t1", "title": "rm -rf build", "kind": "execute" },
            "options": [{ "optionId": "once", "name": "Allow once", "kind": "allow_once" }] } }),
        ],
    );
    let events = feed(
        &mut d,
        &[json!({ "jsonrpc": "2.0", "method": "$/cancel_request", "params": { "requestId": 4 } })],
    );
    assert_eq!(
        events,
        [Event::PermissionResolved {
            request_id: "4".into()
        }]
    );
    assert!(matches!(
        d.command(Command::AnswerPermission {
            request_id: "4".into(),
            option_id: "once".into()
        }),
        Err(DriverError::UnknownRequest(_))
    ));
    // One for a request ACC doesn't know is only shown.
    let events = feed(
        &mut d,
        &[json!({ "jsonrpc": "2.0", "method": "$/cancel_request", "params": { "requestId": "x" } })],
    );
    assert!(matches!(&events[..], [Event::Native { kind, .. }] if kind == "$/cancel_request"));
}

/// opencode's question form: a choice with a typed answer beside it, and
/// a multiple choice.
fn question_form(id: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "elicitation/create", "params": {
        "mode": "form", "sessionId": "s1", "toolCallId": "q1", "message": "Which package manager?",
        "requestedSchema": { "type": "object", "required": ["pm"], "properties": {
            "pm": { "type": "string", "title": "Package manager",
                    "oneOf": [{ "const": "bun", "title": "Bun" }, { "const": "pnpm", "title": "pnpm" }] },
            "pm_custom": { "type": "string", "title": "Package manager (other)" },
            "extras": { "type": "array", "title": "Extras",
                        "items": { "anyOf": [{ "const": "lint", "title": "Lint" }, { "const": "fmt", "title": "Format" }] } }
        } } } })
}

fn requested(events: &[Event]) -> &Event {
    events
        .iter()
        .find(|e| matches!(e, Event::PermissionRequested { .. }))
        .unwrap_or_else(|| panic!("no request in {events:?}"))
}

#[test]
fn form_elicitations_are_questions() {
    let mut d = ready_opencode(json!({}));
    d.command(Command::prompt("set it up")).expect("prompt");
    let events = feed(
        &mut d,
        &[
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call", "toolCallId": "q1", "title": "question",
                        "name": "question", "kind": "other", "status": "in_progress" }),
            ),
            question_form(json!(11)),
            // Its tool call runs on while the question waits.
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "q1", "status": "in_progress" }),
            ),
        ],
    );
    let Event::PermissionRequested {
        request_id,
        title,
        options,
        kind,
        item_id,
        native,
        ..
    } = requested(&events)
    else {
        unreachable!()
    };
    assert_eq!(request_id, "11");
    assert_eq!(title, "Which package manager?");
    assert_eq!(*kind, BlockKind::Question);
    assert_eq!(item_id.as_deref(), Some("q1"));
    let ids: Vec<&str> = options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, ["decline", "cancel"], "two questions: answered as a whole");
    let qs = crate::question::parse(native);
    assert_eq!(qs.len(), 2, "the typed answer folds into its choice");
    assert_eq!(qs[0].id.as_deref(), Some("pm"), "required first");
    assert_eq!(qs[0].question, "Package manager");
    assert_eq!(qs[0].options[0].label, "Bun");
    assert!(qs[1].multi_select);
    assert_eq!(
        states(&events).last(),
        Some(&RunState::Blocked {
            kind: BlockKind::Question
        })
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::PermissionResolved { .. }))
    );

    // Labels map back to values; an answer that isn't an option is typed.
    let answers = vec![
        vec!["yarn".to_owned()],
        vec!["Lint".to_owned(), "Format".to_owned()],
    ];
    let reply = one(&d
        .command(Command::AnswerPermission {
            request_id: "11".into(),
            option_id: crate::question::encode(&answers),
        })
        .expect("answer"));
    assert_eq!(
        reply,
        json!({ "jsonrpc": "2.0", "id": 11, "result": { "action": "accept",
                "content": { "pm_custom": "yarn", "extras": ["lint", "fmt"] } } })
    );

    feed(&mut d, &[question_form(json!(12))]);
    let reply = one(&d
        .command(Command::AnswerPermission {
            request_id: "12".into(),
            option_id: "pnpm".into(),
        })
        .expect("answer"));
    assert_eq!(
        reply["result"],
        json!({ "action": "accept", "content": { "pm": "pnpm" } })
    );

    feed(&mut d, &[question_form(json!(13))]);
    let reply = one(&d
        .command(Command::AnswerPermission {
            request_id: "13".into(),
            option_id: "decline".into(),
        })
        .expect("decline"));
    assert_eq!(reply["result"], json!({ "action": "decline" }));

    // Interrupting cancels an open form, then the turn.
    feed(&mut d, &[question_form(json!(14))]);
    let msgs = sent(&d.command(Command::Interrupt).expect("interrupt"));
    assert_eq!(
        msgs[0],
        json!({ "jsonrpc": "2.0", "id": 14, "result": { "action": "cancel" } })
    );
    assert_eq!(msgs[1]["method"], "session/cancel");

    // Only forms were advertised.
    feed(
        &mut d,
        &[
            json!({ "jsonrpc": "2.0", "id": 15, "method": "elicitation/create", "params": {
            "mode": "url", "sessionId": "s1", "message": "Log in", "url": "https://x", "elicitationId": "e" } }),
        ],
    );
    assert_eq!(
        one(&d.poll_transmit()),
        json!({ "jsonrpc": "2.0", "id": 15, "result": { "action": "decline" } })
    );
}

#[test]
fn a_single_choice_is_answered_with_its_option() {
    let mut d = ready_opencode(json!({}));
    let events = feed(
        &mut d,
        &[
            json!({ "jsonrpc": "2.0", "id": 3, "method": "elicitation/create", "params": {
            "mode": "form", "sessionId": "s1", "message": "Proceed?",
            "requestedSchema": { "type": "object", "properties": {
                "go": { "type": "boolean", "title": "Go" },
            } } } }),
        ],
    );
    let Event::PermissionRequested { options, native, .. } = requested(&events) else {
        unreachable!()
    };
    let ids: Vec<&str> = options.iter().map(|o| o.id.as_str()).collect();
    assert_eq!(ids, ["Yes", "No", "decline", "cancel"]);
    let qs = crate::question::parse(native);
    assert_eq!(
        (qs[0].question.as_str(), qs[0].header.as_deref()),
        ("Proceed?", Some("Go"))
    );
    let reply = one(&d
        .command(Command::AnswerPermission {
            request_id: "3".into(),
            option_id: "Yes".into(),
        })
        .expect("answer"));
    assert_eq!(
        reply["result"],
        json!({ "action": "accept", "content": { "go": true } })
    );
}

#[test]
fn retries_compaction_and_failed_turns() {
    let mut d = ready_opencode(json!({}));
    let prompt = one(&d.command(Command::prompt("go")).expect("prompt"));
    let events = feed(
        &mut d,
        &[
            update(
                "s1",
                json!({ "sessionUpdate": "session_info_update", "_meta": { "opencode/retry": {
                    "attempt": 2, "nextRetryAt": "2026-10-02T12:00:05.000Z",
                    "error": { "type": "provider.rate-limit", "message": "Rate limit exceeded", "status": 429 } } } }),
            ),
            update(
                "s1",
                json!({ "sessionUpdate": "session_info_update", "_meta": { "opencode/retry": null } }),
            ),
            update(
                "s1",
                json!({ "sessionUpdate": "compaction_update", "compactionId": "m1", "status": "in_progress" }),
            ),
            update(
                "s1",
                json!({ "sessionUpdate": "compaction_summary_chunk", "compactionId": "m1",
                        "content": { "type": "text", "text": "So far" } }),
            ),
            update(
                "s1",
                json!({ "sessionUpdate": "compaction_update", "compactionId": "m1", "status": "completed",
                        "summary": [{ "type": "text", "text": "So far" }] }),
            ),
            update(
                "s1",
                json!({ "sessionUpdate": "compaction_update", "compactionId": "m2", "status": "failed",
                        "error": "Context too large" }),
            ),
            result(
                prompt["id"].clone(),
                json!({ "stopReason": "error", "error": { "code": -32603, "message": "Provider unavailable" } }),
            ),
        ],
    );
    let messages: Vec<(RunState, Option<String>)> = events
        .iter()
        .filter_map(|e| match e {
            Event::StateChanged(s) => Some((s.state.clone(), s.message.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        messages,
        [
            (
                working(),
                Some("Retrying (attempt 2): Rate limit exceeded".into())
            ),
            (working(), None),
            (working(), Some("Compacting".into())),
            (RunState::Error, Some("Provider unavailable".into())),
        ]
    );
    assert!(events.contains(&Event::Notice {
        message: "Conversation compacted".into()
    }));
    assert!(events.contains(&Event::Notice {
        message: "Compaction failed: Context too large".into()
    }));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Native { kind, .. } if kind == "compaction_summary_chunk"))
    );
    assert_eq!(events.last(), Some(&Event::TurnCompleted));

    // Without the capability (older opencode), the marker says the same.
    let events = feed(
        &mut d,
        &[update(
            "s1",
            json!({ "sessionUpdate": "session_info_update",
                    "_meta": { "opencode/compaction": { "status": "started", "messageId": "m3", "reason": "auto" } } }),
        )],
    );
    assert_eq!(states(&events), [working()]);
}

#[test]
fn credits_are_not_dollars() {
    let mut d = ready_copilot();
    let events = feed(
        &mut d,
        &[update(
            "s1",
            json!({ "sessionUpdate": "usage_update", "used": 10, "size": 100,
                    "cost": { "amount": 3.5, "currency": "AI Credits" } }),
        )],
    );
    assert_eq!(
        events,
        [Event::Usage(Usage {
            context_used: Some(10),
            context_window: Some(100),
            other_cost: Some(Cost {
                amount: 3.5,
                currency: "AI Credits".into()
            }),
            ..Usage::default()
        })]
    );
}

#[test]
fn failed_prompt_shows_provider_status_and_retry_delay() {
    let mut d = ready_opencode(json!({}));
    let error_message = |d: &mut AcpDriver, data: Value| {
        let prompt = one(&d.command(Command::prompt("go")).expect("prompt"));
        let events = feed(
            d,
            &[json!({ "jsonrpc": "2.0", "id": prompt["id"], "error": {
                "code": -32603, "message": "Internal error: Rate limit reached", "data": data } })],
        );
        assert_eq!(events.last(), Some(&Event::TurnCompleted));
        events
            .iter()
            .find_map(|e| match e {
                Event::StateChanged(s) if s.state == RunState::Error => s.message.clone(),
                _ => None,
            })
            .expect("error state")
    };
    // The frame opencode 2.4.3 sends for a rate-limited turn (#66631).
    assert_eq!(
        error_message(
            &mut d,
            json!({ "service": "session", "errorName": "provider.rate-limit",
                    "status": 429, "retryAfterMs": 60_000 })
        ),
        "Internal error: Rate limit reached (429), retry in 60 s"
    );
    assert_eq!(
        error_message(&mut d, json!({ "status": 503 })),
        "Internal error: Rate limit reached (503)"
    );
    assert_eq!(
        error_message(&mut d, json!({ "retryAfterMs": 1_500 })),
        "Internal error: Rate limit reached, retry in 2 s"
    );
    assert_eq!(
        error_message(&mut d, json!({ "service": "session" })),
        "Internal error: Rate limit reached"
    );
}

#[test]
fn reached_quota_says_so_and_when_it_resets() {
    let mut d = ready_opencode(json!({}));
    let error_message = |d: &mut AcpDriver, error: Value| {
        let prompt = one(&d.command(Command::prompt("go")).expect("prompt"));
        let events = feed(
            d,
            &[json!({ "jsonrpc": "2.0", "id": prompt["id"], "error": error })],
        );
        assert_eq!(events.last(), Some(&Event::TurnCompleted));
        events
            .iter()
            .find_map(|e| match e {
                Event::StateChanged(s) if s.state == RunState::Error => s.message.clone(),
                _ => None,
            })
            .expect("error state")
    };
    // The frames opencode 2.6.7 sends (#73743), with and without a delay.
    assert_eq!(
        error_message(
            &mut d,
            json!({ "code": -32003, "message": "Weekly limit reached",
                    "data": { "service": "session", "errorName": "provider.quota",
                              "status": 429, "retryAfterMs": 3_600_000 } })
        ),
        "Quota reached: Weekly limit reached (429), retry in 1 h"
    );
    assert_eq!(
        error_message(
            &mut d,
            json!({ "code": -32003, "message": "Monthly limit reached",
                    "data": { "service": "session", "errorName": "provider.quota", "status": 429 } })
        ),
        "Quota reached: Monthly limit reached (429)"
    );
    // The quotas-and-limits RFD's shape.
    assert_eq!(
        error_message(
            &mut d,
            json!({ "code": -32003, "message": "5-hour limit reached",
                    "data": { "poolId": "plan", "meterId": "five-hour",
                              "resetsAt": "2026-10-06T18:00:00Z" } })
        ),
        "Quota reached: 5-hour limit reached, resets 2026-10-06 18:00 UTC"
    );
    // Every field is optional, and `null` means not reported.
    assert_eq!(
        error_message(
            &mut d,
            json!({ "code": -32003, "message": "Quota exceeded",
                    "data": { "poolId": null, "meterId": null, "resetsAt": null } })
        ),
        "Quota exceeded"
    );
    assert_eq!(
        error_message(&mut d, json!({ "code": -32003, "message": "Limit reached" })),
        "Quota reached: Limit reached"
    );
}

#[test]
fn reached_quota_is_named_outside_a_prompt_too() {
    let mut d = ready_opencode(json!({}));
    let req = set_option(&mut d, OptionId::Model, "mock/mock-2");
    let events = feed(
        &mut d,
        &[json!({ "jsonrpc": "2.0", "id": req["id"], "error": {
            "code": -32003, "message": "Limit reached", "data": { "resetsAt": "2026-10-06T18:00:00Z" } } })],
    );
    assert!(
        events.iter().any(|e| matches!(e, Event::Notice { message }
            if message.ends_with(": Quota reached: Limit reached, resets 2026-10-06 18:00 UTC"))),
        "{events:?}"
    );
}

#[test]
fn delays_and_reset_times_read_well() {
    for (secs, want) in [
        (60, "60 s"),
        (119, "119 s"),
        (120, "2 min"),
        (121, "3 min"),
        (3_541, "1 h"),
        (5_400, "1 h 30 min"),
        (604_800, "168 h"),
    ] {
        assert_eq!(delay(secs), want);
    }
    for (at, want) in [
        ("2026-10-06T18:00:00Z", Some("2026-10-06 18:00 UTC")),
        ("2026-10-06T18:00:00.123+00:00", Some("2026-10-06 18:00 UTC")),
        ("2026-10-06T20:00:00+02:00", Some("2026-10-06 20:00 UTC+02:00")),
        ("2026-10-06T18:00:00", None),
        ("2026-10-06", None),
        ("2026-10-06é18:00:00Z", None),
        ("in a while, when it is ready", None),
        ("", None),
    ] {
        assert_eq!(reset_time(at).as_deref(), want, "{at}");
    }
}

#[test]
fn opencode_tool_names_classify_its_calls() {
    let mut d = ready_opencode(json!({}));
    let events = feed(
        &mut d,
        &[
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call", "toolCallId": "p1", "title": "src/a.rs",
                        "name": "patch", "kind": "other", "status": "pending", "rawInput": {} }),
            ),
            // A subagent known by name before its input arrives.
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call", "toolCallId": "a1", "title": "subagent",
                        "name": "subagent", "kind": "think", "status": "pending", "rawInput": {} }),
            ),
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call", "toolCallId": "g1", "title": "docs",
                        "name": "context7_get_library_docs", "kind": "search", "status": "pending",
                        "rawInput": { "query": "x" } }),
            ),
        ],
    );
    let kinds: Vec<(&str, ItemKind)> = events
        .iter()
        .filter_map(|e| match e {
            Event::ItemStarted { id, kind, .. } => Some((id.as_str(), *kind)),
            _ => None,
        })
        .collect();
    assert_eq!(
        kinds,
        [
            ("p1", ItemKind::FileChange),
            ("a1", ItemKind::Subagent),
            ("g1", ItemKind::ToolCall)
        ]
    );
    let Some(Event::ItemStarted { detail, .. }) = events.last() else {
        panic!("{events:?}")
    };
    assert!(
        matches!(detail, ItemDetail::Tool { tool, kind: crate::item::ToolKind::Read, .. }
            if tool == "context7_get_library_docs"),
        "{detail:?}"
    );
}

#[test]
fn cursor_tool_calls_started_before_their_input() {
    let mut d = ready_copilot();
    d.command(Command::prompt("go")).expect("prompt");
    let events = feed(
        &mut d,
        &[
            // Cursor 2026.10.22 announces the call while the model writes it.
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call", "toolCallId": "sh1", "title": "Terminal",
                        "kind": "execute", "status": "pending", "rawInput": {} }),
            ),
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "sh1", "title": "`cargo test`",
                        "rawInput": { "command": "cargo test" } }),
            ),
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "",
                        "kind": "think", "status": "pending", "rawInput": {} }),
            ),
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1",
                        "rawInput": { "subagent_type": "explore" } }),
            ),
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1",
                        "rawInput": { "subagent_type": "explore", "prompt": "Map the crate" } }),
            ),
            // The approval repeats the call without its input.
            json!({ "jsonrpc": "2.0", "id": 5, "method": "session/request_permission", "params": {
                "sessionId": "s1", "toolCall": { "toolCallId": "sh1", "rawInput": {} },
                "options": [{ "optionId": "allow-once", "name": "Allow", "kind": "allow_once" }] } }),
        ],
    );
    let subagents: Vec<&Event> = events
        .iter()
        .filter(|e| matches!(e, Event::ItemStarted { id, kind: ItemKind::Subagent, .. } if id == "t1"))
        .collect();
    assert_eq!(subagents.len(), 1, "upgraded once its prompt arrived");
    let Event::ItemStarted { detail, .. } = subagents[0] else {
        unreachable!()
    };
    assert!(
        matches!(detail, ItemDetail::Subagent { agent: Some(a), prompt: Some(p), .. }
            if a == "explore" && p == "Map the crate"),
        "{detail:?}"
    );
    let Event::PermissionRequested { detail, native, .. } = requested(&events) else {
        unreachable!()
    };
    assert!(
        matches!(detail, Some(ItemDetail::Command { command, .. }) if command == "cargo test"),
        "{detail:?}"
    );
    assert_eq!(native, &json!({ "command": "cargo test" }));
}

#[test]
fn advertised_title_and_close_are_used() {
    let caps = json!({ "sessionCapabilities": { "title": {}, "close": {} } });
    let mut d = ready_opencode(caps);
    let rename = one(&d
        .command(Command::Rename {
            name: "Build fixes".into(),
        })
        .expect("rename"));
    assert_eq!(rename["method"], "session/set_title");
    assert_eq!(
        rename["params"],
        json!({ "sessionId": "s1", "title": "Build fixes" })
    );
    let events = feed(&mut d, &[result(rename["id"].clone(), json!({}))]);
    assert_eq!(
        events,
        [Event::TitleChanged {
            title: "Build fixes".into()
        }]
    );

    let msgs = sent(&d.command(Command::New).expect("new"));
    assert_eq!(msgs[0]["method"], "session/close");
    assert_eq!(msgs[0]["params"], json!({ "sessionId": "s1" }));
    assert_eq!(msgs[1]["method"], "session/new");
    let events = feed(
        &mut d,
        &[
            result(msgs[0]["id"].clone(), json!({})),
            result(msgs[1]["id"].clone(), opencode_session("s2", "mock/mock-1")),
        ],
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::SessionStarted { native_id, .. } if native_id == "s2"))
    );

    // Without them: the slash command, and no close.
    let mut d = ready_copilot();
    let rename = one(&d
        .command(Command::Rename {
            name: "Build fixes".into(),
        })
        .expect("rename"));
    assert_eq!(rename["params"]["prompt"][0]["text"], "/rename Build fixes");
    assert_eq!(
        one(&d.command(Command::New).expect("new"))["method"],
        "session/new"
    );
}

#[test]
fn cursor_lists_tui_builtins_and_yolo_permission() {
    let mut d = driver(Harness::Cursor, Start::New);
    let names: Vec<_> = d.commands().iter().map(|c| c.name.as_str()).collect();
    for need in [
        "model",
        "plan",
        "ask",
        "mcp",
        "summarize",
        "btw",
        "config",
        "clear",
    ] {
        assert!(names.contains(&need), "missing {need} in {names:?}");
    }
    let perm = d
        .options()
        .iter()
        .find(|o| o.id == OptionId::Permission)
        .expect("permission");
    assert_eq!(perm.values, ["default", "auto-review", "yolo"]);
    assert_eq!(perm.apply, Apply::Restart);
    assert_eq!(perm.current.as_deref(), Some("default"));

    d.command(Command::SetOption {
        id: OptionId::Permission,
        value: "force".into(),
    })
    .expect("set");
    assert_eq!(d.launch(None).args, ["--yolo", "acp"]);

    let mcp = d.commands().iter().find(|c| c.name == "mcp").unwrap();
    assert_eq!(mcp.exec, Exec::Terminal);
    assert!(matches!(
        d.command(Command::Invoke {
            name: "mcp".into(),
            args: String::new()
        }),
        Err(DriverError::Unsupported { .. })
    ));
}

#[test]
fn opencode_auto_permission_is_enforced_live_without_spawn_flag() {
    let mut cfg = AcpConfig::new("/tmp", Start::New);
    cfg.permission = Some("auto".into());
    let mut d = AcpDriver::new(Harness::Opencode, cfg);
    let perm = d
        .options()
        .iter()
        .find(|o| o.id == OptionId::Permission)
        .expect("permission");
    assert_eq!(perm.current.as_deref(), Some("auto"));
    assert_eq!(perm.apply, Apply::Live);
    // `opencode acp` rejects `--auto` in 2.4.5+; launch args stay `["acp"]`.
    assert_eq!(d.launch(None).args, ["acp"]);
    let names: Vec<_> = d.commands().iter().map(|c| c.name.as_str()).collect();
    assert!(names.contains(&"compact") && names.contains(&"undo"), "{names:?}");

    // Open session, then send a permission request: driver auto-approves live.
    let init = one(&d.handshake());
    let _ = feed(
        &mut d,
        &[result(
            init["id"].as_str().unwrap(),
            json!({ "protocolVersion": 1 }),
        )],
    );
    let new_req = one(&d.poll_transmit());
    let _ = feed(
        &mut d,
        &[result(
            new_req["id"].as_str().unwrap(),
            json!({ "sessionId": "s1" }),
        )],
    );
    let _ = d.poll_transmit();

    let perm_req = json!({
        "jsonrpc": "2.0",
        "id": 42,
        "method": "session/request_permission",
        "params": {
            "sessionId": "s1",
            "toolCall": { "toolCallId": "tc1", "title": "run tests", "kind": "execute" },
            "options": [
                { "optionId": "once", "name": "Allow once", "kind": "allow_once" },
                { "optionId": "deny", "name": "Reject", "kind": "reject_once" }
            ]
        }
    });
    let events = feed(&mut d, &[perm_req]);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::PermissionRequested { .. })),
        "auto mode must not block: {events:?}"
    );
    assert!(events.iter().any(|e| matches!(
        e,
        Event::ItemApproval { id, approval }
            if id == "tc1" && approval.approved_by == ApprovedBy::Policy && approval.mode.as_deref() == Some("auto")
    )));
    let reply = one(&d.poll_transmit());
    assert_eq!(reply["id"], 42);
    assert_eq!(reply["result"]["outcome"]["outcome"], "selected");
    assert_eq!(reply["result"]["outcome"]["optionId"], "once");

    // Switching back to `default` live restores interactive prompting.
    d.command(Command::SetOption {
        id: OptionId::Permission,
        value: "default".into(),
    })
    .expect("set default");
    let perm_req_2 = json!({
        "jsonrpc": "2.0",
        "id": 43,
        "method": "session/request_permission",
        "params": {
            "sessionId": "s1",
            "toolCall": { "toolCallId": "tc2", "title": "rm file", "kind": "execute" },
            "options": [
                { "optionId": "once", "name": "Allow once", "kind": "allow_once" },
                { "optionId": "deny", "name": "Reject", "kind": "reject_once" }
            ]
        }
    });
    let events2 = feed(&mut d, &[perm_req_2]);
    assert!(
        events2
            .iter()
            .any(|e| matches!(e, Event::PermissionRequested { .. }))
    );
    assert!(d.poll_transmit().is_empty());
}

#[test]
fn background_work_reporting_after_a_cancel_does_not_resume_the_run() {
    let mut d = ready_copilot();
    let prompt = one(&d.command(Command::prompt("start the server")).expect("prompt"));
    let prompt_id = prompt["id"].clone();
    feed(
        &mut d,
        &[update(
            "s1",
            json!({ "sessionUpdate": "tool_call", "toolCallId": "bg1", "title": "npm start",
                    "kind": "execute", "status": "in_progress", "rawInput": { "command": "npm start" } }),
        )],
    );
    d.command(Command::Interrupt).expect("interrupt");
    let events = feed(&mut d, &[result(prompt_id, json!({ "stopReason": "cancelled" }))]);
    assert_eq!(states(&events), [RunState::Idle]);

    // The background shell goes on: its updates reach the item only.
    let events = feed(
        &mut d,
        &[
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "bg1", "status": "in_progress",
                        "content": [{ "type": "content", "content": { "type": "text", "text": "listening" } }] }),
            ),
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "bg1", "status": "completed" }),
            ),
        ],
    );
    assert!(states(&events).is_empty(), "{events:?}");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ItemUpdated { id, .. } if id == "bg1"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ItemCompleted { id, .. } if id == "bg1"))
    );
    assert!(!events.iter().any(|e| matches!(e, Event::ItemStarted { .. })));
}

/// Antigravity 1.5.10 and opencode 2.3: a turn the agent starts on its own
/// after `session/prompt` replied (background work woke it) gets no reply,
/// so it ends once the agent is silent with nothing running or pending.
#[test]
fn a_woken_turn_ends_with_silence_once_nothing_runs() {
    let mut d = ready_copilot();
    let prompt = one(&d
        .command(Command::prompt("start it in the background"))
        .expect("prompt"));
    assert_eq!(d.quiet_after_ms(), None, "a prompt's turn has its reply");
    feed(
        &mut d,
        &[result(prompt["id"].clone(), json!({ "stopReason": "end_turn" }))],
    );
    assert_eq!(d.quiet_after_ms(), None, "nothing to end");
    assert!(d.on_quiet().is_empty());

    // Woken: a tool call that asks first.
    let events = feed(
        &mut d,
        &[
            update("s1", text_chunk("agent_message_chunk", "It finished; checking.")),
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "cat out.log",
                        "kind": "execute", "status": "pending", "rawInput": { "command": "cat out.log" } }),
            ),
            json!({ "jsonrpc": "2.0", "id": 7, "method": "session/request_permission", "params": {
                "sessionId": "s1", "toolCall": { "toolCallId": "t1" },
                "options": [{ "optionId": "allow", "name": "Allow", "kind": "allow_once" }] } }),
        ],
    );
    assert_eq!(
        states(&events),
        [
            working(),
            RunState::Blocked {
                kind: BlockKind::Permission
            }
        ]
    );
    assert_eq!(d.quiet_after_ms(), None, "waiting on the user");
    let answer = d.command(Command::AnswerPermission {
        request_id: "7".into(),
        option_id: "allow".into(),
    });
    assert!(!answer.expect("answer").is_empty());
    assert_eq!(d.quiet_after_ms(), None, "the agent has the answer");
    feed(
        &mut d,
        &[update(
            "s1",
            json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "in_progress" }),
        )],
    );
    assert_eq!(d.quiet_after_ms(), None, "a tool call is running");
    assert!(d.on_quiet().is_empty());
    feed(
        &mut d,
        &[
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "completed" }),
            ),
            update("s1", text_chunk("agent_message_chunk", "All good.")),
        ],
    );
    assert_eq!(d.quiet_after_ms(), Some(WOKEN_TURN_QUIET_MS));
    let events = d.on_quiet();
    assert_eq!(states(&events), [RunState::Done]);
    assert!(matches!(events.last(), Some(Event::TurnCompleted)));
    assert!(events.iter().any(|e| matches!(
        e,
        Event::ItemCompleted {
            status: ItemStatus::Completed,
            ..
        }
    )));
    assert_eq!(d.quiet_after_ms(), None);

    // A reply that ends it after all (another client's prompt) is no second end.
    let events = feed(&mut d, &[result("other-9", json!({ "stopReason": "end_turn" }))]);
    assert!(events.is_empty(), "{events:?}");

    // Another wake opens a new turn, which silence ends again.
    let events = feed(
        &mut d,
        &[update("s1", text_chunk("agent_message_chunk", "Again."))],
    );
    assert_eq!(states(&events), [working()]);
    assert_eq!(d.quiet_after_ms(), Some(WOKEN_TURN_QUIET_MS));
}

/// opencode 2.3 runs subagents in the background: the call returns at once
/// with `status: "running"`, the child streams afterwards, and the turn
/// that started it ends before the child reports.
#[test]
fn an_opencode_background_subagent_runs_until_its_child_goes_quiet() {
    let mut d = ready_copilot();
    let prompt = one(&d
        .command(Command::prompt("explore in the background"))
        .expect("prompt"));
    let child_meta = json!({ "opencode/child-session": { "id": "ses_child", "parentID": "s1" } });
    let events = feed(
        &mut d,
        &[
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call", "toolCallId": "sub1", "name": "subagent",
                        "title": "subagent", "kind": "think", "status": "pending", "rawInput": {} }),
            ),
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "sub1", "status": "in_progress",
                        "rawInput": { "agent": "explore", "description": "Look around", "prompt": "List files" } }),
            ),
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "sub1", "status": "completed",
                        "content": [{ "type": "content", "content": { "type": "text",
                            "text": "The subagent is working in the background (sessionID: ses_child)." } }],
                        "rawOutput": { "metadata": { "sessionID": "ses_child", "status": "running" } } }),
            ),
            update("s1", text_chunk("agent_message_chunk", "started")),
            result(prompt["id"].clone(), json!({ "stopReason": "end_turn" })),
        ],
    );
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, Event::ItemCompleted { id, .. } if id == "sub1"))
    );
    assert_eq!(states(&events).last(), Some(&RunState::Waiting));
    let running = events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::ItemUpdated { id, detail, .. } if id == "sub1" => Some(detail.clone()),
            _ => None,
        })
        .expect("subagent updated");
    let ItemDetail::Subagent {
        background,
        output,
        child,
        ..
    } = running
    else {
        panic!("subagent")
    };
    assert!(background);
    assert_eq!(output, None, "the launch notice is no report");
    assert_eq!(child.as_deref(), Some("ses_child"));

    // The child works on after the turn: under its subagent, without
    // opening a turn of the parent's.
    let mut chunk = text_chunk("agent_message_chunk", "Found ");
    chunk["_meta"] = child_meta.clone();
    let mut more = text_chunk("agent_message_chunk", "two files.");
    more["_meta"] = child_meta;
    let events = feed(&mut d, &[update("s1", chunk), update("s1", more)]);
    assert!(states(&events).is_empty(), "{events:?}");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ItemStarted { parent: Some(p), .. } if p == "sub1"))
    );
    assert_eq!(d.quiet_after_ms(), Some(WOKEN_TURN_QUIET_MS));

    // Quiet: the child is done, its last message the report.
    let events = d.on_quiet();
    assert_eq!(states(&events), [RunState::Done]);
    assert!(!events.iter().any(|e| matches!(e, Event::TurnCompleted)));
    let done = events
        .iter()
        .find_map(|e| match e {
            Event::ItemCompleted { id, detail, .. } if id == "sub1" => Some(detail.clone()),
            _ => None,
        })
        .expect("subagent completed");
    let ItemDetail::Subagent { output, status, .. } = done else {
        panic!("subagent detail")
    };
    assert_eq!(output.as_deref(), Some("Found two files."));
    assert_eq!(status.as_deref(), Some("completed"));
    assert_eq!(d.quiet_after_ms(), None);
}

/// An opencode 2.2.7 driver with a session open; its `initialize` result
/// advertises steering in the top-level `_meta`, beside `agentCapabilities`.
fn ready_steerable(meta: Value) -> AcpDriver {
    let mut d = driver(Harness::Opencode, Start::New);
    let init = one(&d.handshake());
    let mut r = init_result(json!({ "loadSession": true }));
    r["_meta"] = meta;
    feed(&mut d, &[result(init["id"].clone(), r)]);
    let new = one(&d.poll_transmit());
    feed(&mut d, &[result(new["id"].clone(), json!({ "sessionId": "s1" }))]);
    d.take_events();
    d
}

#[test]
fn a_prompt_during_a_turn_steers_when_advertised() {
    let mut d = ready_steerable(json!({ "steering": { "supported": true } }));
    // Idle: a normal prompt.
    let first = one(&d.command(Command::prompt("fix the build")).expect("prompt"));
    assert_eq!(first["method"], "session/prompt");
    d.take_events();
    // Running: `_session/steering`.
    let steer = one(&d.command(Command::prompt("also run clippy")).expect("steer"));
    assert_eq!(steer["method"], "_session/steering");
    assert_eq!(steer["params"]["sessionId"], "s1");
    assert_eq!(
        steer["params"]["prompt"],
        json!([{ "type": "text", "text": "also run clippy" }])
    );
    assert_eq!(
        prompts(&d.take_events()),
        [("prompt-2".to_owned(), "also run clippy".to_owned())]
    );
    feed(
        &mut d,
        &[result(steer["id"].clone(), json!({ "outcome": "injected" }))],
    );
    assert!(d.poll_transmit().is_empty());
    // The turn is still the first prompt's.
    let events = feed(
        &mut d,
        &[result(first["id"].clone(), json!({ "stopReason": "end_turn" }))],
    );
    assert!(events.contains(&Event::TurnCompleted));
    // Idle again: a normal prompt.
    let next = one(&d.command(Command::prompt("thanks")).expect("prompt"));
    assert_eq!(next["method"], "session/prompt");
}

#[test]
fn a_steer_that_missed_the_turn_is_sent_as_a_prompt() {
    let mut d = ready_steerable(json!({ "steering": { "supported": true } }));
    let go = one(&d.command(Command::prompt("go")).expect("prompt"));
    let steer = one(&d.command(Command::prompt("late")).expect("steer"));
    // The turn ended while the steer was on its way.
    feed(
        &mut d,
        &[result(go["id"].clone(), json!({ "stopReason": "end_turn" }))],
    );
    feed(
        &mut d,
        &[result(
            steer["id"].clone(),
            json!({ "outcome": "promptRequired", "reason": "noRunningTurn" }),
        )],
    );
    let resent = one(&d.poll_transmit());
    assert_eq!(resent["method"], "session/prompt");
    assert_eq!(resent["params"]["prompt"][0]["text"], "late");
    // Shown once, when it was steered; the resend doesn't show it again.
    assert_eq!(
        prompts(&d.take_events()),
        [
            ("prompt-1".to_owned(), "go".to_owned()),
            ("prompt-2".to_owned(), "late".to_owned())
        ]
    );
    // Its turn is an echoed one: the agent's replay of the prompt isn't
    // shown either, and the next prompt is a normal one.
    let events = feed(
        &mut d,
        &[
            update(
                "s1",
                json!({ "sessionUpdate": "user_message_chunk", "content": { "type": "text", "text": "late" } }),
            ),
            result(resent["id"].clone(), json!({ "stopReason": "end_turn" })),
        ],
    );
    assert!(prompts(&events).is_empty(), "{events:?}");
    assert!(events.contains(&Event::TurnCompleted));
    let next = one(&d.command(Command::prompt("thanks")).expect("prompt"));
    assert_eq!(next["method"], "session/prompt");
}

#[test]
fn a_missed_steer_steers_a_turn_that_began_meanwhile() {
    let mut d = ready_steerable(json!({ "steering": { "supported": true } }));
    let go = one(&d.command(Command::prompt("go")).expect("prompt"));
    let steer = one(&d.command(Command::prompt("late")).expect("steer"));
    feed(
        &mut d,
        &[result(go["id"].clone(), json!({ "stopReason": "end_turn" }))],
    );
    // Another prompt starts the next turn before the steer's answer comes.
    let again = one(&d.command(Command::prompt("again")).expect("prompt"));
    assert_eq!(again["method"], "session/prompt");
    d.take_events();
    feed(
        &mut d,
        &[result(
            steer["id"].clone(),
            json!({ "outcome": "promptRequired", "reason": "noRunningTurn" }),
        )],
    );
    let resent = one(&d.poll_transmit());
    assert_eq!(resent["method"], "_session/steering");
    assert_eq!(resent["params"]["prompt"][0]["text"], "late");
    assert!(prompts(&d.take_events()).is_empty(), "shown once already");
}

#[test]
fn no_steering_without_the_capability() {
    for meta in [Value::Null, json!({ "steering": { "supported": false } })] {
        let mut d = ready_steerable(meta);
        d.command(Command::prompt("go")).expect("prompt");
        let second = one(&d.command(Command::prompt("more")).expect("prompt"));
        assert_eq!(second["method"], "session/prompt");
    }
}

/// An Antigravity driver with a session open, as agy `version` announces itself.
fn ready_antigravity(version: &str) -> AcpDriver {
    let mut d = driver(Harness::Antigravity, Start::New);
    let init = one(&d.handshake());
    let mut r = init_result(json!({ "loadSession": true }));
    r["agentInfo"] = json!({ "name": "Antigravity ACP Server", "version": version });
    feed(&mut d, &[result(init["id"].clone(), r)]);
    let new = one(&d.poll_transmit());
    feed(
        &mut d,
        &[result(new["id"].clone(), antigravity_session("s1", "default"))],
    );
    d.poll_transmit();
    d.take_events();
    d
}

#[test]
fn antigravity_takes_a_second_prompt_into_the_running_turn() {
    let mut d = ready_antigravity("1.5.31");
    let first = one(&d.command(Command::prompt("go")).expect("prompt"));
    d.take_events();
    // agy advertises no steering: a second `session/prompt` steers.
    let second = one(&d.command(Command::prompt("more")).expect("prompt"));
    assert_eq!(second["method"], "session/prompt");
    assert_eq!(
        prompts(&d.take_events()),
        [("prompt-2".to_owned(), "more".to_owned())]
    );
    // The first prompt's answer doesn't end the turn...
    let events = feed(
        &mut d,
        &[
            update("s1", text_chunk("agent_message_chunk", "one two")),
            result(first["id"].clone(), json!({ "stopReason": "end_turn" })),
            update("s1", text_chunk("agent_message_chunk", " three")),
        ],
    );
    assert!(!events.contains(&Event::TurnCompleted), "{events:?}");
    assert_eq!(states(&events), [working()]);
    // ...the second's does, once.
    let events = feed(
        &mut d,
        &[result(
            second["id"].clone(),
            json!({ "stopReason": "end_turn", "usage": { "inputTokens": 7 } }),
        )],
    );
    assert_eq!(states(&events), [RunState::Done]);
    assert_eq!(events.iter().filter(|e| **e == Event::TurnCompleted).count(), 1);
    // Idle again: a normal prompt opens a new turn.
    let next = one(&d.command(Command::prompt("thanks")).expect("prompt"));
    assert_eq!(next["method"], "session/prompt");
    let events = feed(
        &mut d,
        &[result(next["id"].clone(), json!({ "stopReason": "end_turn" }))],
    );
    assert!(events.contains(&Event::TurnCompleted));
}

#[test]
fn a_superseded_reply_still_counts_its_usage() {
    // The first turn ended just as the second prompt went out: agy answers
    // the first with its usage and runs the second as the next turn, which
    // ACC already shows as part of this one.
    let mut d = ready_antigravity("1.5.31");
    let first = one(&d.command(Command::prompt("go")).expect("prompt"));
    let second = one(&d.command(Command::prompt("more")).expect("prompt"));
    let events = feed(
        &mut d,
        &[result(
            first["id"].clone(),
            json!({ "stopReason": "end_turn", "usage": { "inputTokens": 5 } }),
        )],
    );
    assert!(!events.contains(&Event::TurnCompleted));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Usage(u) if u.input_tokens == Some(5))),
        "{events:?}"
    );
    let events = feed(
        &mut d,
        &[result(second["id"].clone(), json!({ "stopReason": "end_turn" }))],
    );
    assert_eq!(states(&events), [RunState::Done]);
}

#[test]
fn antigravity_before_1_5_31_queues_a_second_prompt_as_its_own_turn() {
    let mut d = ready_antigravity("1.5.30");
    let first = one(&d.command(Command::prompt("go")).expect("prompt"));
    let second = one(&d.command(Command::prompt("more")).expect("prompt"));
    assert_eq!(second["method"], "session/prompt");
    let events = feed(
        &mut d,
        &[result(first["id"].clone(), json!({ "stopReason": "end_turn" }))],
    );
    assert!(events.contains(&Event::TurnCompleted));
}

#[test]
fn steering_survives_a_snapshot_and_reads_the_old_bool() {
    let restore = |state: Value| serde_json::from_value::<AcpDriver>(state).expect("restore");
    let second_method = |mut d: AcpDriver| {
        d.command(Command::prompt("go")).expect("prompt");
        one(&d.command(Command::prompt("more")).expect("prompt"))["method"].clone()
    };
    let agy = ready_antigravity("1.5.31");
    let state = agy.snapshot().expect("snapshot");
    assert_eq!(state["steering"], "prompt");
    assert_eq!(second_method(restore(state)), "session/prompt");
    // Before `Steering`, a snapshot kept only whether steering was advertised.
    let mut old = ready_steerable(Value::Null).snapshot().expect("snapshot");
    old["steering"] = json!(true);
    assert_eq!(second_method(restore(old.clone())), "_session/steering");
    old["steering"] = json!(false);
    assert_eq!(second_method(restore(old)), "session/prompt");
}

#[test]
fn system_prompt_rides_on_session_requests_when_advertised() {
    let mut cfg = AcpConfig::new("/tmp", Start::New);
    cfg.system_prompt = Some("Answer in Norwegian.".into());
    let mut d = AcpDriver::new(Harness::Opencode, cfg);
    let init = one(&d.handshake());
    feed(
        &mut d,
        &[result(
            init["id"].clone(),
            init_result(json!({ "sessionCapabilities": { "systemPrompt": {} } })),
        )],
    );
    let new = one(&d.poll_transmit());
    assert_eq!(new["method"], "session/new");
    assert_eq!(
        new["params"]["systemPrompt"],
        json!({ "mode": "append", "content": [{ "type": "text", "text": "Answer in Norwegian." }] })
    );
    // /new keeps it.
    feed(
        &mut d,
        &[result(new["id"].clone(), opencode_session("s1", "mock/mock-1"))],
    );
    let _ = d.poll_transmit();
    let again = one(&d.command(Command::New).unwrap());
    assert_eq!(again["params"]["systemPrompt"]["mode"], "append");
}

#[test]
fn system_prompt_on_resume_and_not_without_one() {
    let mut cfg = AcpConfig::new(
        "/tmp",
        Start::Resume {
            session_id: "s9".into(),
        },
    );
    cfg.system_prompt = Some("Be brief.".into());
    let mut d = AcpDriver::new(Harness::Opencode, cfg);
    let init = one(&d.handshake());
    feed(
        &mut d,
        &[result(
            init["id"].clone(),
            init_result(json!({ "loadSession": true, "sessionCapabilities": { "systemPrompt": {} } })),
        )],
    );
    let load = one(&d.poll_transmit());
    assert_eq!(load["method"], "session/load");
    assert_eq!(load["params"]["sessionId"], "s9");
    assert_eq!(load["params"]["systemPrompt"]["content"][0]["text"], "Be brief.");

    let mut d = driver(Harness::Opencode, Start::New);
    let init = one(&d.handshake());
    feed(&mut d, &[result(init["id"].clone(), init_result(json!({})))]);
    let new = one(&d.poll_transmit());
    assert!(new["params"].get("systemPrompt").is_none());
}

#[test]
fn system_prompt_rides_on_fork_and_antigravity_meta_counts() {
    let mut cfg = AcpConfig::new("/tmp", Start::New);
    cfg.system_prompt = Some("Be brief.".into());
    let mut d = AcpDriver::new(Harness::Antigravity, cfg);
    let init = one(&d.handshake());
    // agy 1.5.25 advertises it only under `_meta.antigravity`.
    let events = feed(
        &mut d,
        &[result(
            init["id"].clone(),
            init_result(json!({
                "sessionCapabilities": { "fork": {} },
                "_meta": { "antigravity": { "systemPrompt": { "append": true } } },
            })),
        )],
    );
    assert!(!events.iter().any(|e| matches!(e, Event::Notice { .. })));
    let new = one(&d.poll_transmit());
    assert!(new["params"].get("systemPrompt").is_none());
    assert_eq!(
        new["params"]["_meta"]["antigravity"]["systemPrompt"]["append"],
        "Be brief."
    );
    feed(
        &mut d,
        &[result(new["id"].clone(), antigravity_session("s1", "default"))],
    );
    let _ = d.poll_transmit();
    let fork = one(&d.command(Command::Fork).expect("fork"));
    assert_eq!(fork["method"], "session/fork");
    assert_eq!(fork["params"]["sessionId"], "s1");
    assert!(fork["params"].get("systemPrompt").is_none());
    assert_eq!(
        fork["params"]["_meta"]["antigravity"]["systemPrompt"]["append"],
        "Be brief."
    );
    feed(
        &mut d,
        &[result(fork["id"].clone(), antigravity_session("s2", "default"))],
    );
    let _ = d.poll_transmit();
    // The prompt itself carries nothing extra.
    let prompt = one(&d.command(Command::prompt("hi")).expect("prompt"));
    assert_eq!(prompt["params"]["sessionId"], "s2");
    assert_eq!(prompt["params"]["prompt"][0]["text"], "hi");
}

#[test]
fn prompts_wait_for_in_flight_fork_or_new_session() {
    let mut d = driver(Harness::Opencode, Start::New);
    let init = one(&d.handshake());
    feed(
        &mut d,
        &[result(
            init["id"].clone(),
            init_result(json!({ "sessionCapabilities": { "fork": {} } })),
        )],
    );
    let new = one(&d.poll_transmit());
    feed(
        &mut d,
        &[result(new["id"].clone(), opencode_session("s1", "mock/mock-1"))],
    );
    let _ = d.poll_transmit();

    // Prompt sent right after `Command::Fork` waits for `session/fork` and lands on `s2`.
    let fork = one(&d.command(Command::Fork).expect("fork"));
    assert_eq!(fork["method"], "session/fork");
    assert!(d.command(Command::prompt("on fork")).unwrap().is_empty());
    feed(
        &mut d,
        &[result(fork["id"].clone(), opencode_session("s2", "mock/mock-1"))],
    );
    let flushed = sent(&d.poll_transmit());
    let prompt = flushed
        .iter()
        .find(|m| m["method"] == "session/prompt")
        .expect("flushed prompt");
    assert_eq!(prompt["params"]["sessionId"], "s2");
    assert_eq!(prompt["params"]["prompt"][0]["text"], "on fork");

    // A rejected fork flushes queued prompts onto the existing session `s2`.
    let fork2 = one(&d.command(Command::Fork).expect("fork2"));
    assert!(d.command(Command::prompt("still s2")).unwrap().is_empty());
    feed(
        &mut d,
        &[json!({"jsonrpc": "2.0", "id": fork2["id"], "error": {"code": -32000, "message": "busy"}})],
    );
    let flushed = sent(&d.poll_transmit());
    let prompt = flushed
        .iter()
        .find(|m| m["method"] == "session/prompt")
        .expect("flushed prompt after fork error");
    assert_eq!(prompt["params"]["sessionId"], "s2");
    assert_eq!(prompt["params"]["prompt"][0]["text"], "still s2");
}

#[test]
fn system_prompt_goes_in_the_first_prompt_when_the_agent_cant_take_it() {
    let mut cfg = AcpConfig::new("/tmp", Start::New);
    cfg.system_prompt = Some("Be brief.".into());
    let mut d = AcpDriver::new(Harness::Opencode, cfg);
    let init = one(&d.handshake());
    let events = feed(
        &mut d,
        &[result(
            init["id"].clone(),
            init_result(json!({ "sessionCapabilities": { "fork": {} } })),
        )],
    );
    assert!(!states(&events).contains(&RunState::Error));
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Notice { message } if message.contains("system prompt")))
    );
    let new = one(&d.poll_transmit());
    assert_eq!(new["method"], "session/new");
    assert!(new["params"].get("systemPrompt").is_none());
    // A prompt sent before the session opens is the first one, too.
    assert!(d.command(Command::prompt("hi")).expect("queued").is_empty());
    feed(
        &mut d,
        &[result(new["id"].clone(), opencode_session("s1", "mock/mock-1"))],
    );
    let first = sent(&d.poll_transmit())
        .into_iter()
        .find(|m| m["method"] == "session/prompt")
        .expect("first prompt");
    let injected = "<system-prompt>\nBe brief.\n</system-prompt>\n\nhi";
    assert_eq!(first["params"]["prompt"][0]["text"], injected);
    // The user sees what they wrote, even if the agent repeats it.
    let mut events = d.take_events();
    events.extend(feed(
        &mut d,
        &[
            update("s1", text_chunk("user_message_chunk", injected)),
            result(first["id"].clone(), json!({ "stopReason": "end_turn" })),
        ],
    ));
    assert_eq!(prompts(&events), [("prompt-1".to_owned(), "hi".to_owned())]);
    // Only the first prompt carries it; a fork keeps its history, so it doesn't either.
    let second = one(&d.command(Command::prompt("more")).expect("prompt"));
    assert_eq!(second["params"]["prompt"][0]["text"], "more");
    feed(
        &mut d,
        &[result(second["id"].clone(), json!({ "stopReason": "end_turn" }))],
    );
    let fork = one(&d.command(Command::Fork).expect("fork"));
    assert!(fork["params"].get("systemPrompt").is_none());
    feed(
        &mut d,
        &[result(fork["id"].clone(), opencode_session("s2", "mock/mock-1"))],
    );
    let _ = d.poll_transmit();
    let in_fork = one(&d.command(Command::prompt("forked")).expect("prompt"));
    assert_eq!(in_fork["params"]["prompt"][0]["text"], "forked");
    feed(
        &mut d,
        &[result(in_fork["id"].clone(), json!({ "stopReason": "end_turn" }))],
    );
    // /new opens a fresh session, whose first prompt carries it again.
    let new = one(&d.command(Command::New).expect("new"));
    feed(
        &mut d,
        &[result(new["id"].clone(), opencode_session("s3", "mock/mock-1"))],
    );
    let _ = d.poll_transmit();
    let again = one(&d.command(Command::prompt("x")).expect("prompt"));
    assert_eq!(
        again["params"]["prompt"][0]["text"],
        "<system-prompt>\nBe brief.\n</system-prompt>\n\nx"
    );
}

#[test]
fn a_first_slash_command_stays_a_command_and_the_system_prompt_waits() {
    let mut cfg = AcpConfig::new("/tmp", Start::New);
    cfg.system_prompt = Some("Be brief.".into());
    let mut d = AcpDriver::new(Harness::Opencode, cfg);
    let init = one(&d.handshake());
    feed(&mut d, &[result(init["id"].clone(), init_result(json!({})))]);
    let new = one(&d.poll_transmit());
    feed(
        &mut d,
        &[result(new["id"].clone(), opencode_session("s1", "mock/mock-1"))],
    );
    let _ = d.poll_transmit();
    let c = one(&d.command(Command::Compact { hint: None }).expect("compact"));
    assert_eq!(c["params"]["prompt"][0]["text"], "/compact");
    feed(
        &mut d,
        &[result(c["id"].clone(), json!({ "stopReason": "end_turn" }))],
    );
    let first = one(&d.command(Command::prompt("hi")).expect("prompt"));
    assert_eq!(
        first["params"]["prompt"][0]["text"],
        "<system-prompt>\nBe brief.\n</system-prompt>\n\nhi"
    );
}

#[test]
fn a_replayed_first_prompt_hides_the_injected_system_prompt() {
    let mut cfg = AcpConfig::new(
        "/tmp",
        Start::Resume {
            session_id: "s9".into(),
        },
    );
    cfg.system_prompt = Some("Be brief.".into());
    let mut d = AcpDriver::new(Harness::Cursor, cfg);
    let init = one(&d.handshake());
    feed(
        &mut d,
        &[result(
            init["id"].clone(),
            init_result(json!({ "loadSession": true })),
        )],
    );
    let load = one(&d.poll_transmit());
    assert!(load["params"].get("systemPrompt").is_none());
    let events = feed(
        &mut d,
        &[
            update(
                "s9",
                text_chunk(
                    "user_message_chunk",
                    "<system-prompt>\nBe brief.\n</system-prompt>\n\nhi",
                ),
            ),
            result(load["id"].clone(), json!({})),
        ],
    );
    assert_eq!(prompts(&events), [("item-1".to_owned(), "hi".to_owned())]);
    // A loaded session had its first prompt already.
    let prompt = one(&d.command(Command::prompt("next")).expect("prompt"));
    assert_eq!(prompt["params"]["prompt"][0]["text"], "next");
}

#[test]
fn ask_for_plan_rides_in_the_system_prompt_or_is_skipped_with_a_notice() {
    use crate::progress::ASK_FOR_PLAN;
    let mut cfg = AcpConfig::new("/tmp", Start::New);
    cfg.ask_for_plan = true;
    let mut d = AcpDriver::new(Harness::Opencode, cfg.clone());
    let init = one(&d.handshake());
    feed(
        &mut d,
        &[result(
            init["id"].clone(),
            init_result(json!({ "sessionCapabilities": { "systemPrompt": {} } })),
        )],
    );
    let new = one(&d.poll_transmit());
    assert_eq!(new["params"]["systemPrompt"]["content"][0]["text"], ASK_FOR_PLAN);

    // Without the capability the session still opens, without the nudge.
    let mut d = AcpDriver::new(Harness::Opencode, cfg);
    let init = one(&d.handshake());
    let events = feed(&mut d, &[result(init["id"].clone(), init_result(json!({})))]);
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Notice { message } if message.contains("to-do list")))
    );
    assert!(!states(&events).contains(&RunState::Error));
    let new = one(&d.poll_transmit());
    assert_eq!(new["method"], "session/new");
    assert!(new["params"].get("systemPrompt").is_none());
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

#[test]
fn session_mcp_servers_ride_along_when_a_session_opens() {
    let mut cfg = AcpConfig::new("/home/v/proj", Start::New);
    cfg.mcp_servers = vec![crate::session::SessionMcpServer {
        name: "acc_ui".into(),
        command: "sh".into(),
        args: vec!["/s.sh".into()],
        env: [("ACC_UI_SESSION".to_owned(), "s1".to_owned())].into(),
        ..Default::default()
    }];
    let mut d = AcpDriver::new(Harness::Copilot, cfg);
    let init = one(&d.handshake());
    feed(
        &mut d,
        &[result(
            init["id"].clone(),
            init_result(json!({ "loadSession": true })),
        )],
    );
    let new = one(&d.poll_transmit());
    assert_eq!(new["method"], "session/new");
    assert_eq!(
        new["params"]["mcpServers"],
        json!([{ "name": "acc_ui", "command": "sh", "args": ["/s.sh"],
            "env": [{ "name": "ACC_UI_SESSION", "value": "s1" }] }])
    );
    // Without servers the list stays empty, as before.
    let mut d = driver(Harness::Copilot, Start::New);
    let init = one(&d.handshake());
    feed(
        &mut d,
        &[result(
            init["id"].clone(),
            init_result(json!({ "loadSession": true })),
        )],
    );
    assert_eq!(one(&d.poll_transmit())["params"]["mcpServers"], json!([]));
}

fn http_mcp_config() -> AcpConfig {
    let mut cfg = AcpConfig::new("/home/v/proj", Start::New);
    cfg.mcp_servers = vec![crate::session::SessionMcpServer {
        name: "planui".into(),
        url: Some("https://planui.example/mcp".into()),
        headers: [("Authorization".to_owned(), "Bearer t".to_owned())].into(),
        ..Default::default()
    }];
    cfg
}

#[test]
fn http_mcp_servers_ride_along_when_the_agent_advertises_mcp_capabilities_http() {
    // Antigravity 1.5.26 advertises `mcpCapabilities.http` in `agy acp`.
    let mut d = AcpDriver::new(Harness::Antigravity, http_mcp_config());
    let init = one(&d.handshake());
    feed(
        &mut d,
        &[result(
            init["id"].clone(),
            init_result(json!({ "mcpCapabilities": { "http": true, "sse": false } })),
        )],
    );
    let new = one(&d.poll_transmit());
    assert_eq!(new["method"], "session/new");
    let http = json!([{ "type": "http", "name": "planui", "url": "https://planui.example/mcp",
        "headers": [{ "name": "Authorization", "value": "Bearer t" }] }]);
    assert_eq!(new["params"]["mcpServers"], http);
    // /new and fork keep them.
    feed(&mut d, &[result(new["id"].clone(), copilot_session("s1"))]);
    let _ = d.poll_transmit();
    let again = sent(&d.command(Command::New).unwrap())
        .into_iter()
        .find(|m| m["method"] == "session/new")
        .unwrap();
    assert_eq!(again["params"]["mcpServers"], http);
}

#[test]
fn http_mcp_servers_fail_the_session_when_the_agent_cant_take_them() {
    let mut d = AcpDriver::new(Harness::Antigravity, http_mcp_config());
    let init = one(&d.handshake());
    let events = feed(
        &mut d,
        &[result(
            init["id"].clone(),
            init_result(json!({ "mcpCapabilities": { "http": false } })),
        )],
    );
    let message = events
        .iter()
        .find_map(|e| match e {
            Event::StateChanged(s) if s.state == RunState::Error => s.message.clone(),
            _ => None,
        })
        .unwrap();
    assert!(message.contains("mcpCapabilities.http"), "{message}");
    assert!(d.poll_transmit().is_empty());

    // A client that joined later refuses to open another session with them.
    let mut cfg = http_mcp_config();
    cfg.start = Start::Attach;
    let mut d = AcpDriver::new(Harness::Antigravity, cfg);
    feed(
        &mut d,
        &[
            result(json!("other-0"), init_result(json!({}))),
            result(json!("other-1"), copilot_session("s1")),
        ],
    );
    assert!(matches!(
        d.command(Command::New),
        Err(DriverError::Unsupported { .. })
    ));
}

// Subagent sessions, stable in ACP schema 1.34. The frames follow the
// examples on the schema's Subagents page.

fn subagent_update(owner: &str, fields: Value) -> Value {
    let mut u = json!({ "sessionUpdate": "subagent_update" });
    u.as_object_mut()
        .expect("object")
        .extend(fields.as_object().expect("object").clone());
    update(owner, u)
}

fn started<'a>(events: &'a [Event], want: &str) -> (&'a ItemKind, &'a Option<ItemId>, &'a ItemDetail) {
    events
        .iter()
        .find_map(|e| match e {
            Event::ItemStarted {
                id,
                kind,
                parent,
                detail,
                ..
            } if id == want => Some((kind, parent, detail)),
            _ => None,
        })
        .unwrap_or_else(|| panic!("{want} not started in {events:#?}"))
}

/// The last detail reported for item `want`.
fn last_detail(events: &[Event], want: &str) -> ItemDetail {
    events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::ItemStarted { id, detail, .. }
            | Event::ItemUpdated { id, detail, .. }
            | Event::ItemCompleted { id, detail, .. }
                if id == want =>
            {
                Some(detail.clone())
            }
            _ => None,
        })
        .unwrap_or_else(|| panic!("no detail for {want}"))
}

fn completed(events: &[Event], want: &str) -> Option<ItemStatus> {
    events.iter().find_map(|e| match e {
        Event::ItemCompleted { id, status, .. } if id == want => Some(*status),
        _ => None,
    })
}

#[test]
fn handshake_advertises_subagent_sessions() {
    let mut d = driver(Harness::Copilot, Start::New);
    let init = one(&d.handshake());
    assert_eq!(init["params"]["clientCapabilities"]["subagents"], json!({}));
}

#[test]
fn announced_child_runs_under_its_task_call() {
    let mut d = ready_copilot();
    let ev = feed(
        &mut d,
        &[
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call", "toolCallId": "call_001", "title": "Task", "kind": "other",
                    "status": "in_progress",
                    "rawInput": { "subagent_type": "investigator", "description": "Investigate Windows tests",
                        "prompt": "Find out why the integration tests fail on Windows." } }),
            ),
            subagent_update(
                "s1",
                json!({ "sessionId": "sess_child_1", "title": "Test investigator",
                    "description": "Investigates platform-specific test failures.", "capabilities": { "cancel": {} } }),
            ),
            subagent_update(
                "s1",
                json!({ "sessionId": "sess_child_1", "state": { "state": "running" } }),
            ),
            // The child's own tool call reuses an id of the parent's.
            update(
                "sess_child_1",
                json!({ "sessionUpdate": "tool_call", "toolCallId": "call_001", "title": "Run the integration tests",
                    "kind": "execute", "status": "pending" }),
            ),
            json!({ "jsonrpc": "2.0", "id": 12, "method": "session/request_permission", "params": {
                "sessionId": "sess_child_1", "toolCall": { "toolCallId": "call_001" },
                "options": [
                    { "optionId": "allow-once", "name": "Allow once", "kind": "allow_once" },
                    { "optionId": "reject-once", "name": "Reject", "kind": "reject_once" } ] } }),
        ],
    );
    let (kind, _, _) = started(&ev, "call_001");
    assert_eq!(*kind, ItemKind::Subagent);
    let (kind, parent, _) = started(&ev, "sess_child_1/call_001");
    assert_eq!(*kind, ItemKind::CommandExecution);
    assert_eq!(parent.as_deref(), Some("call_001"));
    let ItemDetail::Subagent { child, status, .. } = last_detail(&ev, "call_001") else {
        panic!("subagent")
    };
    assert_eq!(child.as_deref(), Some("sess_child_1"));
    assert_eq!(status.as_deref(), Some("running"));
    let asked = ev.iter().find_map(|e| match e {
        Event::PermissionRequested { item_id, .. } => Some(item_id.clone()),
        _ => None,
    });
    assert_eq!(asked, Some(Some("sess_child_1/call_001".to_owned())));

    let ev = feed(
        &mut d,
        &[
            update(
                "sess_child_1",
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "call_001", "status": "completed" }),
            ),
            update(
                "sess_child_1",
                text_chunk("agent_message_chunk", "The temp path is wrong."),
            ),
            subagent_update(
                "s1",
                json!({ "sessionId": "sess_child_1", "state": { "state": "idle", "stopReason": "end_turn" } }),
            ),
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "call_001", "status": "completed",
                    "content": [ { "type": "session", "sessionId": "sess_child_1" },
                        { "type": "content", "content": { "type": "text", "text": "The temp path is wrong." } } ] }),
            ),
        ],
    );
    assert!(
        ev.iter()
            .any(|e| matches!(e, Event::PermissionResolved { request_id } if request_id == "12"))
    );
    assert_eq!(
        completed(&ev, "sess_child_1/call_001"),
        Some(ItemStatus::Completed)
    );
    let message = ev.iter().find_map(|e| match e {
        Event::ItemStarted {
            kind: ItemKind::AgentMessage,
            parent,
            ..
        } => Some(parent.clone()),
        _ => None,
    });
    assert_eq!(message, Some(Some("call_001".to_owned())));
    assert_eq!(completed(&ev, "call_001"), Some(ItemStatus::Completed));
    let ItemDetail::Subagent {
        agent,
        output,
        status,
        ..
    } = last_detail(&ev, "call_001")
    else {
        panic!("subagent")
    };
    assert_eq!(agent.as_deref(), Some("investigator"));
    assert_eq!(status.as_deref(), Some("idle"));
    assert_eq!(output.as_deref(), Some("The temp path is wrong."));
}

#[test]
fn a_child_sessions_plan_belongs_to_its_subagent_item() {
    let mut d = ready_copilot();
    let ev = feed(
        &mut d,
        &[
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call", "toolCallId": "call_001", "title": "Task", "kind": "other",
                    "status": "in_progress",
                    "rawInput": { "subagent_type": "investigator", "description": "Investigate",
                        "prompt": "Look." } }),
            ),
            subagent_update(
                "s1",
                json!({ "sessionId": "sess_child_1", "title": "Investigator" }),
            ),
            update(
                "sess_child_1",
                json!({ "sessionUpdate": "plan", "entries": [
                    { "content": "Reproduce", "status": "in_progress", "priority": "high" } ] }),
            ),
        ],
    );
    let plan = ev
        .iter()
        .find_map(|e| match e {
            Event::Plan(p) => Some(p),
            _ => None,
        })
        .expect("plan");
    assert_eq!(plan.parent.as_deref(), Some("call_001"));
    assert_eq!(plan.entries[0].content, "Reproduce");
}

#[test]
fn child_without_a_tool_call_follows_its_work_state() {
    let mut d = ready_copilot();
    let ev = feed(
        &mut d,
        &[
            subagent_update(
                "s1",
                json!({ "sessionId": "sess_child_1", "title": "Test investigator",
                    "description": "Investigates platform-specific test failures." }),
            ),
            update(
                "sess_child_1",
                json!({ "sessionUpdate": "session_message", "messageId": "msg_from_parent_1",
                    "senderSessionId": "s1", "recipientSessionId": "sess_child_1", "senderMessageId": "msg_to_child_1",
                    "content": [ { "type": "text", "text": "Find out why the integration tests fail on Windows." } ] }),
            ),
            subagent_update(
                "s1",
                json!({ "sessionId": "sess_child_1", "state": { "state": "running" } }),
            ),
            // Its own subagent nests under it.
            subagent_update(
                "sess_child_1",
                json!({ "sessionId": "sess_grandchild", "title": "Log reader" }),
            ),
            // The report comes back to the parent, streamed.
            update(
                "s1",
                json!({ "sessionUpdate": "session_message", "messageId": "report_1",
                    "senderSessionId": "sess_child_1", "recipientSessionId": "s1" }),
            ),
            update(
                "s1",
                json!({ "sessionUpdate": "session_message_chunk", "messageId": "report_1",
                    "content": { "type": "text", "text": "Tests fail " } }),
            ),
            update(
                "s1",
                json!({ "sessionUpdate": "session_message_chunk", "messageId": "report_1",
                    "content": { "type": "text", "text": "on path length." } }),
            ),
        ],
    );
    let (kind, parent, _) = started(&ev, "subagent:sess_child_1");
    assert_eq!((*kind, parent.as_deref()), (ItemKind::Subagent, None));
    let (kind, parent, _) = started(&ev, "subagent:sess_grandchild");
    assert_eq!(
        (*kind, parent.as_deref()),
        (ItemKind::Subagent, Some("subagent:sess_child_1"))
    );
    let ItemDetail::Subagent {
        tool,
        agent,
        description,
        prompt,
        child,
        status,
        output,
        ..
    } = last_detail(&ev, "subagent:sess_child_1")
    else {
        panic!("subagent")
    };
    assert_eq!(tool, "subagent_update");
    assert_eq!(agent.as_deref(), Some("Test investigator"));
    assert_eq!(description, "Investigates platform-specific test failures.");
    assert_eq!(
        prompt.as_deref(),
        Some("Find out why the integration tests fail on Windows.")
    );
    assert_eq!(child.as_deref(), Some("sess_child_1"));
    assert_eq!(status.as_deref(), Some("running"));
    assert_eq!(output.as_deref(), Some("Tests fail on path length."));
    // Messages between sessions aren't the user's.
    assert!(!ev.iter().any(|e| matches!(
        e,
        Event::ItemStarted {
            kind: ItemKind::UserMessage,
            ..
        }
    )));

    // A failure ends the child's work, not the child.
    let ev = feed(
        &mut d,
        &[subagent_update(
            "s1",
            json!({ "sessionId": "sess_child_1", "state": { "state": "idle", "stopReason": "error",
                "error": { "code": -32000, "message": "Authentication required" } } }),
        )],
    );
    assert_eq!(completed(&ev, "subagent:sess_child_1"), Some(ItemStatus::Failed));
    let ItemDetail::Subagent { status, .. } = last_detail(&ev, "subagent:sess_child_1") else {
        panic!("subagent")
    };
    assert_eq!(status.as_deref(), Some("error"));
    assert!(
        states(&ev).is_empty(),
        "a child's state isn't the session's: {ev:#?}"
    );

    // More work for the same child starts its item again.
    let ev = feed(
        &mut d,
        &[subagent_update(
            "s1",
            json!({ "sessionId": "sess_child_1", "state": { "state": "running" } }),
        )],
    );
    let (kind, _, _) = started(&ev, "subagent:sess_child_1");
    assert_eq!(*kind, ItemKind::Subagent);
}

#[test]
fn session_message_without_known_participants_stays_native() {
    let mut d = ready_copilot();
    let ev = feed(
        &mut d,
        &[
            subagent_update("s1", json!({ "sessionId": "sess_child_1" })),
            update(
                "sess_child_1",
                json!({ "sessionUpdate": "session_message", "messageId": "m1",
                    "content": [ { "type": "text", "text": "From somewhere" } ] }),
            ),
        ],
    );
    assert!(
        ev.iter()
            .any(|e| matches!(e, Event::Native { kind, .. } if kind == "session_message"))
    );
    let ItemDetail::Subagent { prompt, .. } = last_detail(&ev, "subagent:sess_child_1") else {
        panic!("subagent")
    };
    assert_eq!(prompt, None);
}

#[test]
fn updates_of_an_unannounced_session_are_ignored() {
    let mut d = ready_copilot();
    let ev = feed(
        &mut d,
        &[update("sess_other", text_chunk("agent_message_chunk", "hi"))],
    );
    assert!(
        !ev.iter().any(|e| matches!(e, Event::ItemStarted { .. })),
        "{ev:#?}"
    );
}

fn error_reply(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

/// A resuming driver that has sent `session/load` (or `session/resume`).
fn resuming(harness: Harness, caps: Value) -> (AcpDriver, Value) {
    let mut d = driver(
        harness,
        Start::Resume {
            session_id: "gone".into(),
        },
    );
    d.handshake();
    feed(&mut d, &[result("acc-0", init_result(caps))]);
    let open = one(&d.poll_transmit());
    (d, open)
}

#[test]
fn a_session_the_agent_does_not_have_is_reported_as_not_found() {
    // Antigravity 1.5.15 answers an unknown id with -32002.
    for (caps, method) in [
        (json!({ "loadSession": true }), "session/load"),
        (
            json!({ "sessionCapabilities": { "resume": {} } }),
            "session/resume",
        ),
    ] {
        let (mut d, open) = resuming(Harness::Antigravity, caps);
        assert_eq!(open["method"], method);
        let events = feed(
            &mut d,
            &[error_reply(
                open["id"].clone(),
                -32002,
                "Resource not found: gone",
            )],
        );
        let Some(Event::StateChanged(s)) = events.first() else {
            panic!("{events:?}")
        };
        assert_eq!(s.state, RunState::Error);
        assert_eq!(s.message.as_deref(), Some("the harness has no session gone"));
        assert_eq!(d.failure(), Some(DriverError::SessionNotFound("gone".into())));
        assert!(!d.replaying);
        // It survives a snapshot.
        let back: AcpDriver = serde_json::from_value(d.snapshot().expect("snapshot")).expect("restore");
        assert_eq!(back.failure(), d.failure());
    }

    // Other errors (and Antigravity before 1.5.15, which said -32603) stay generic.
    let (mut d, open) = resuming(Harness::Antigravity, json!({ "loadSession": true }));
    let events = feed(
        &mut d,
        &[error_reply(open["id"].clone(), -32603, "Internal error")],
    );
    assert_eq!(states(&events), [RunState::Error]);
    assert_eq!(d.failure(), None);
    // -32002 for a new session isn't about a session to resume.
    let mut d = driver(Harness::Antigravity, Start::New);
    d.handshake();
    feed(&mut d, &[result("acc-0", init_result(json!({})))]);
    let new = one(&d.poll_transmit());
    feed(&mut d, &[error_reply(new["id"].clone(), -32002, "nope")]);
    assert_eq!(d.failure(), None);
}

#[test]
fn a_prompt_asked_again_while_loading_still_waits_after_the_reply() {
    // Antigravity 1.5.15 replays history, asks the running session's open
    // prompts again, and only then answers `session/load`.
    let (mut d, open) = resuming(Harness::Antigravity, json!({ "loadSession": true }));
    let events = feed(
        &mut d,
        &[
            update("gone", text_chunk("user_message_chunk", "clean up")),
            update(
                "gone",
                json!({ "sessionUpdate": "tool_call", "toolCallId": "t1", "title": "rm -rf build", "kind": "execute" }),
            ),
            json!({ "jsonrpc": "2.0", "id": 7, "method": "session/request_permission", "params": {
            "sessionId": "gone", "toolCall": { "toolCallId": "t1", "title": "rm -rf build", "kind": "execute" },
            "options": [{ "optionId": "allow-once", "name": "Allow", "kind": "allow_once" }] } }),
            result(open["id"].clone(), antigravity_session("gone", "default")),
        ],
    );
    assert_eq!(
        states(&events),
        [RunState::Blocked {
            kind: BlockKind::Permission
        }],
        "the replay is not live work and the reply doesn't clear the prompt"
    );
    assert!(events.iter().any(|e| matches!(e, Event::SessionStarted { .. })));
    let answer = one(&d
        .command(Command::AnswerPermission {
            request_id: "7".into(),
            option_id: "allow-once".into(),
        })
        .expect("answer"));
    assert_eq!(answer["id"], 7);
    assert_eq!(answer["result"]["outcome"]["optionId"], "allow-once");

    // Without a prompt waiting, the reply leaves the session idle.
    let (mut d, open) = resuming(Harness::Antigravity, json!({ "loadSession": true }));
    let events = feed(
        &mut d,
        &[
            update("gone", text_chunk("user_message_chunk", "hi")),
            result(open["id"].clone(), antigravity_session("gone", "default")),
        ],
    );
    assert_eq!(states(&events), [RunState::Idle]);
}

/// An open Antigravity session `s1`: config options for mode, legacy
/// `modes`/`models` when `legacy`.
fn open_antigravity_with(legacy: bool) -> AcpDriver {
    let mut d = driver(Harness::Antigravity, Start::New);
    let init = one(&d.handshake());
    feed(&mut d, &[result(init["id"].clone(), init_result(json!({})))]);
    let new = one(&d.poll_transmit());
    let session = if legacy {
        json!({ "sessionId": "s1",
            "modes": { "currentModeId": "default",
                "availableModes": [{ "id": "default", "name": "Default" }, { "id": "auto", "name": "Auto" }] },
            "models": { "currentModelId": "m1",
                "availableModels": [{ "modelId": "m1" }, { "modelId": "m2" }] } })
    } else {
        antigravity_session("s1", "default")
    };
    feed(&mut d, &[result(new["id"].clone(), session)]);
    d.poll_transmit();
    d
}

fn set_option(d: &mut AcpDriver, id: OptionId, value: &str) -> Value {
    one(&d
        .command(Command::SetOption {
            id,
            value: value.into(),
        })
        .expect("set"))
}

#[test]
fn a_session_lost_while_open_is_reported_as_not_found() {
    // Antigravity 1.5.23 checks the session first and answers -32002 for one
    // it doesn't have (it used to say -32602, like a bad prompt or option).
    type Send = fn(&mut AcpDriver) -> Value;
    let cases: [(bool, &str, Send); 4] = [
        (false, "session/prompt", |d| {
            one(&d.command(Command::prompt("go")).expect("prompt"))
        }),
        (false, "session/set_config_option", |d| {
            set_option(d, OptionId::Mode, "auto")
        }),
        (true, "session/set_mode", |d| {
            set_option(d, OptionId::Mode, "auto")
        }),
        (true, "session/set_model", |d| {
            set_option(d, OptionId::Model, "m2")
        }),
    ];
    for (legacy, method, send) in cases {
        let mut d = open_antigravity_with(legacy);
        let req = send(&mut d);
        assert_eq!(req["method"], method);
        let events = feed(
            &mut d,
            &[error_reply(req["id"].clone(), -32002, "Resource not found: s1")],
        );
        let errors: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::StateChanged(s) => Some((s.state.clone(), s.message.clone())),
                _ => None,
            })
            .filter(|(s, _)| *s == RunState::Error)
            .collect();
        assert_eq!(
            errors,
            [(RunState::Error, Some("the harness has no session s1".to_owned()))],
            "{method}: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, Event::Notice { .. })),
            "{method}: not a rejected option: {events:?}"
        );
        assert_eq!(
            events.last() == Some(&Event::TurnCompleted),
            method == "session/prompt",
            "{method}: {events:?}"
        );
        assert_eq!(
            d.failure(),
            Some(DriverError::SessionNotFound("s1".into())),
            "{method}"
        );
        let back: AcpDriver = serde_json::from_value(d.snapshot().expect("snapshot")).expect("restore");
        assert_eq!(back.failure(), d.failure());
    }

    // -32602 (Antigravity before 1.5.23) stays a failed prompt or a
    // rejected option.
    let mut d = open_antigravity_with(false);
    let prompt = one(&d.command(Command::prompt("go")).expect("prompt"));
    let events = feed(
        &mut d,
        &[error_reply(prompt["id"].clone(), -32602, "Invalid params")],
    );
    assert!(states(&events).contains(&RunState::Error));
    assert_eq!(d.failure(), None);
    let set = set_option(&mut d, OptionId::Mode, "auto");
    let events = feed(
        &mut d,
        &[error_reply(set["id"].clone(), -32602, "Invalid params")],
    );
    assert_eq!(
        events,
        [Event::Notice {
            message: "Couldn't change the setting: Invalid params".into()
        }]
    );
    assert_eq!(d.failure(), None);
}

/// An opencode session whose background subagent (child session
/// `ses_child`) runs on after the prompt that launched it.
fn opencode_with_background_child() -> AcpDriver {
    let mut d = driver(Harness::Opencode, Start::New);
    d.handshake();
    feed(&mut d, &[result("acc-0", init_result(json!({})))]);
    let new = one(&d.poll_transmit());
    feed(&mut d, &[result(new["id"].clone(), json!({ "sessionId": "s1" }))]);
    d.poll_transmit();
    let prompt = one(&d.command(Command::prompt("launch")).expect("prompt"));
    let events = feed(
        &mut d,
        &[
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call", "toolCallId": "sub1", "name": "subagent",
                        "title": "subagent", "kind": "think", "status": "in_progress",
                        "rawInput": { "agent": "general", "description": "Look", "prompt": "Look" } }),
            ),
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "sub1", "status": "completed",
                        "rawOutput": { "metadata": { "sessionID": "ses_child", "status": "running" } } }),
            ),
            result(prompt["id"].clone(), json!({ "stopReason": "end_turn" })),
        ],
    );
    assert_eq!(states(&events).last(), Some(&RunState::Waiting));
    d.take_events();
    d
}

fn opencode_asks(id: u64, tool: &str, child: Option<&str>) -> Value {
    let mut call = json!({ "toolCallId": tool, "name": "shell", "title": tool, "kind": "execute",
                           "status": "pending", "rawInput": { "command": "ls" } });
    if let Some(child) = child {
        call["_meta"] = json!({ "opencode/child-session": { "id": child, "parentID": "s1", "depth": 1 } });
    }
    json!({ "jsonrpc": "2.0", "id": id, "method": "session/request_permission", "params": {
        "sessionId": "s1", "toolCall": call,
        "options": [{ "optionId": "once", "name": "Allow once", "kind": "allow_once" }] } })
}

fn withdrawn(id: u64) -> Value {
    json!({ "jsonrpc": "2.0", "method": "$/cancel_request", "params": { "requestId": id } })
}

fn resolved(events: &[Event]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::PermissionResolved { request_id } => Some(request_id.as_str()),
            _ => None,
        })
        .collect()
}

const PERMISSION: RunState = RunState::Blocked {
    kind: BlockKind::Permission,
};
const QUESTION: RunState = RunState::Blocked {
    kind: BlockKind::Question,
};

#[test]
fn interrupt_cancels_the_turns_requests_and_keeps_background_ones() {
    let mut d = opencode_with_background_child();
    let prompt = one(&d.command(Command::prompt("next")).expect("prompt"));
    feed(
        &mut d,
        &[
            opencode_asks(5, "call_2", None),
            opencode_asks(4, "ses_child:call_1", Some("ses_child")),
        ],
    );
    d.take_events();

    let msgs = sent(&d.command(Command::Interrupt).expect("interrupt"));
    assert_eq!(msgs.len(), 2, "{msgs:?}");
    assert_eq!(msgs[0]["id"], 5);
    assert_eq!(msgs[0]["result"]["outcome"]["outcome"], "cancelled");
    assert_eq!(msgs[1]["method"], "session/cancel");
    assert_eq!(resolved(&d.take_events()), ["5"]);

    let events = feed(
        &mut d,
        &[result(prompt["id"].clone(), json!({ "stopReason": "cancelled" }))],
    );
    assert!(resolved(&events).is_empty());
    assert!(states(&events).is_empty(), "still blocked: {events:?}");
    assert_eq!(d.state.as_ref().map(|s| &s.0), Some(&PERMISSION));
    assert_eq!(d.quiet_after_ms(), None, "a pending permission isn't silence");

    // The agent withdraws it: nothing is left to answer.
    let events = feed(&mut d, &[withdrawn(4)]);
    assert_eq!(resolved(&events), ["4"]);
    assert_eq!(states(&events), [RunState::Waiting]);
    assert!(
        d.command(Command::AnswerPermission {
            request_id: "4".into(),
            option_id: "once".into()
        })
        .is_err()
    );
}

#[test]
fn a_background_childs_form_outlives_the_turn() {
    let mut d = opencode_with_background_child();
    let prompt = one(&d.command(Command::prompt("next")).expect("prompt"));
    // opencode names neither the child nor its tool call here.
    feed(
        &mut d,
        &[
            json!({ "jsonrpc": "2.0", "id": 6, "method": "elicitation/create", "params": {
            "mode": "form", "sessionId": "s1", "message": "Look: Which runtime?",
            "requestedSchema": { "type": "object", "properties": { "q0": { "type": "string" } } } } }),
        ],
    );
    let events = feed(
        &mut d,
        &[
            update("s1", text_chunk("agent_message_chunk", "next")),
            result(prompt["id"].clone(), json!({ "stopReason": "end_turn" })),
        ],
    );
    assert!(resolved(&events).is_empty());
    assert!(states(&events).is_empty(), "still blocked: {events:?}");
    assert_eq!(d.state.as_ref().map(|s| &s.0), Some(&QUESTION));
    d.take_events();
    let answer = one(&d
        .command(Command::AnswerPermission {
            request_id: "6".into(),
            option_id: "decline".into(),
        })
        .expect("still open"));
    assert_eq!(answer["result"]["action"], "decline");
    assert_eq!(states(&d.take_events()), [RunState::Waiting]);
}

#[test]
fn a_job_keeps_its_permission_after_its_call_returned() {
    // The call moves to the background while its permission waits.
    let mut d = opencode_with_background_child();
    let prompt = one(&d.command(Command::prompt("script")).expect("prompt"));
    let events = feed(
        &mut d,
        &[
            opencode_asks(7, "call_script", None),
            update(
                "s1",
                json!({ "sessionUpdate": "tool_call_update", "toolCallId": "call_script", "status": "completed",
                        "rawOutput": { "metadata": { "jobID": "cm_1" } } }),
            ),
            result(prompt["id"].clone(), json!({ "stopReason": "end_turn" })),
        ],
    );
    assert!(resolved(&events).is_empty(), "{events:?}");
    assert_eq!(states(&events).last(), Some(&PERMISSION));

    // It asks again once the call is long done. opencode asks one request
    // at a time, so the first was answered by another client.
    let events = feed(&mut d, &[opencode_asks(8, "call_script", None)]);
    assert_eq!(resolved(&events), ["7"]);
    assert!(!events.iter().any(|e| matches!(e, Event::ItemStarted { .. })));
    let msgs = sent(&d.command(Command::Interrupt).expect("interrupt"));
    assert_eq!(msgs.len(), 1, "only session/cancel: {msgs:?}");
}

#[test]
fn a_foreground_request_still_ends_with_its_turn() {
    let mut d = opencode_with_background_child();
    let prompt = one(&d.command(Command::prompt("next")).expect("prompt"));
    let events = feed(
        &mut d,
        &[
            opencode_asks(9, "call_2", None),
            result(prompt["id"].clone(), json!({ "stopReason": "end_turn" })),
        ],
    );
    assert_eq!(resolved(&events), ["9"]);
    assert_eq!(states(&events).last(), Some(&RunState::Waiting));
}

#[test]
fn a_background_childs_running_tool_isnt_silence_while_its_updates_are_reported() {
    let mut d = opencode_with_background_child();
    let prompt = one(&d.command(Command::prompt("next")).expect("prompt"));
    feed(&mut d, &[opencode_asks(4, "ses_child:call_1", Some("ses_child"))]);
    d.command(Command::AnswerPermission {
        request_id: "4".into(),
        option_id: "once".into(),
    })
    .expect("answer");
    feed(&mut d, &[update("s1", text_chunk("agent_message_chunk", "next"))]);
    assert_eq!(d.quiet_after_ms(), None, "a prompt runs and so does the tool");
    feed(
        &mut d,
        &[result(prompt["id"].clone(), json!({ "stopReason": "end_turn" }))],
    );
    assert_eq!(d.quiet_after_ms(), Some(WOKEN_TURN_QUIET_MS));
}

#[test]
fn a_prompt_to_the_session_new_just_closed_does_not_lose_the_new_one() {
    let caps = json!({ "sessionCapabilities": { "close": {} } });
    let mut d = ready_opencode(caps);
    // In-flight prompt on s1 before `/new` closes s1.
    let prompt = one(&d.command(Command::prompt("go")).expect("prompt"));
    assert_eq!(prompt["params"]["sessionId"], "s1");
    let msgs = sent(&d.command(Command::New).expect("new"));
    assert_eq!(msgs[0]["method"], "session/close");
    feed(
        &mut d,
        &[
            result(msgs[0]["id"].clone(), json!({})),
            error_reply(prompt["id"].clone(), -32002, "Resource not found: s1"),
            result(msgs[1]["id"].clone(), opencode_session("s2", "mock/mock-1")),
        ],
    );
    assert_eq!(d.failure(), None);
    let next = one(&d.command(Command::prompt("again")).expect("prompt"));
    assert_eq!(next["params"]["sessionId"], "s2");
    // Once s2 is open, -32002 for it is a lost session again.
    let events = feed(
        &mut d,
        &[error_reply(next["id"].clone(), -32002, "Resource not found: s2")],
    );
    assert!(states(&events).contains(&RunState::Error));
    assert_eq!(d.failure(), Some(DriverError::SessionNotFound("s2".into())));
}

#[test]
fn vibe_applies_startup_permission_and_agent_config_options() {
    let mut cfg = AcpConfig::new("/proj", Start::New);
    cfg.permission = Some("yolo".into());
    cfg.agent = Some("reviewer".into());
    let mut d = AcpDriver::new(Harness::Vibe, cfg);
    let init = one(&d.handshake());
    let _ = feed(
        &mut d,
        &[result(
            init["id"].as_str().unwrap(),
            json!({
                "protocolVersion": 1,
                "agentCapabilities": { "loadSession": true, "sessionCapabilities": { "fork": {} } },
                "agentInfo": { "name": "@mistralai/mistral-vibe", "version": "3.2.7" }
            }),
        )],
    );
    let new_req = one(&d.poll_transmit());
    let _ = feed(
        &mut d,
        &[result(
            new_req["id"].as_str().unwrap(),
            json!({
                "sessionId": "v1",
                "configOptions": [
                    {
                        "id": "mode", "name": "Session Mode", "category": "mode", "type": "select",
                        "currentValue": "accept-edits",
                        "options": [
                            { "value": "ask", "name": "Ask" },
                            { "value": "accept-edits", "name": "Accept Edits" },
                            { "value": "auto-approve", "name": "Auto Approve" }
                        ]
                    },
                    {
                        "id": "agent", "name": "Agent", "type": "select",
                        "currentValue": "default",
                        "options": [
                            { "value": "default", "name": "Default" },
                            { "value": "reviewer", "name": "Reviewer" }
                        ]
                    }
                ]
            }),
        )],
    );
    let msgs = sent(&d.poll_transmit());
    assert_eq!(msgs.len(), 2, "{msgs:#?}");
    assert_eq!(msgs[0]["method"], "session/set_config_option");
    assert_eq!(msgs[0]["params"]["configId"], "mode");
    assert_eq!(msgs[0]["params"]["value"], "auto-approve");
    assert_eq!(msgs[1]["method"], "session/set_config_option");
    assert_eq!(msgs[1]["params"]["configId"], "agent");
    assert_eq!(msgs[1]["params"]["value"], "reviewer");
}

#[test]
fn vibe_does_not_resend_launch_model_via_set_config_option() {
    let mut cfg = AcpConfig::new("/proj", Start::New);
    cfg.model = Some("mistral-5-nano".into());
    let mut d = AcpDriver::new(Harness::Vibe, cfg);
    let init = one(&d.handshake());
    let _ = feed(
        &mut d,
        &[result(
            init["id"].as_str().unwrap(),
            json!({
                "protocolVersion": 1,
                "agentInfo": { "name": "@mistralai/mistral-vibe", "version": "3.2.7" }
            }),
        )],
    );
    let new_req = one(&d.poll_transmit());
    let _ = feed(
        &mut d,
        &[result(
            new_req["id"].as_str().unwrap(),
            json!({
                "sessionId": "v1",
                "configOptions": [
                    {
                        "id": "model", "name": "Model", "category": "model", "type": "select",
                        "currentValue": "mistral-5-0-nano",
                        "options": [
                            { "value": "mistral-5-0-nano", "name": "Mistral 5 Nano" }
                        ]
                    }
                ]
            }),
        )],
    );
    assert!(sent(&d.poll_transmit()).is_empty());
}

#[test]
fn prompt_while_fork_is_in_flight_waits_for_the_forked_session() {
    let mut d = AcpDriver::new(Harness::Vibe, AcpConfig::new("/proj", Start::New));
    let init = one(&d.handshake());
    let _ = feed(
        &mut d,
        &[result(
            init["id"].as_str().unwrap(),
            json!({
                "protocolVersion": 1,
                "agentCapabilities": { "sessionCapabilities": { "fork": {} } }
            }),
        )],
    );
    let new_req = one(&d.poll_transmit());
    let _ = feed(
        &mut d,
        &[result(
            new_req["id"].as_str().unwrap(),
            json!({ "sessionId": "s1" }),
        )],
    );
    let _ = d.poll_transmit();

    let fork_req = one(&d.command(Command::Fork).unwrap());
    assert_eq!(fork_req["method"], "session/fork");
    // A prompt sent before `session/fork` replies is queued, not sent to `s1`.
    let immediate = d.command(Command::prompt("after fork")).unwrap();
    assert!(immediate.is_empty(), "must queue until fork opens");

    let _ = feed(
        &mut d,
        &[result(
            fork_req["id"].as_str().unwrap(),
            json!({ "sessionId": "s2" }),
        )],
    );
    let flushed = one(&d.poll_transmit());
    assert_eq!(flushed["method"], "session/prompt");
    assert_eq!(flushed["params"]["sessionId"], "s2");
}
