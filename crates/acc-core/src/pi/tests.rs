use super::helpers::strip_ansi;
use super::*;
use crate::event::Panel;

const TURN: &str = include_str!("../../tests/fixtures/pi/rpc-turn-with-dialog.jsonl");
const COMMANDS: &str = include_str!("../../tests/fixtures/pi/rpc-commands.jsonl");
const HANDSHAKE: &str = include_str!("../../tests/fixtures/pi/rpc-handshake.jsonl");
/// pi 1.6.0's stdout and stderr in one log, as the launch script writes
/// them: `switch_session` to a session whose model is gone, then
/// `new_session` after a broken extension appeared, with an extension
/// whose `pi.events` handler throws on every `session_start`.
const DIAGNOSTICS: &str = include_str!("../../tests/fixtures/pi/rpc-1.6.0-diagnostics.jsonl");

/// pi's stdout from a recorded fixture (lines starting `>> ` are what the
/// recorder wrote to stdin).
fn stdout(fixture: &str) -> String {
    fixture
        .lines()
        .filter(|l| !l.starts_with(">> "))
        .map(|l| format!("{l}\n"))
        .collect()
}

fn sent(bytes: &[u8]) -> Vec<Value> {
    String::from_utf8(bytes.to_vec())
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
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

fn notices(events: &[Event]) -> Vec<&str> {
    events
        .iter()
        .filter_map(|e| match e {
            Event::Notice { message } => Some(message.as_str()),
            _ => None,
        })
        .collect()
}

#[test]
fn extension_errors_and_stderr_diagnostics_are_notices() {
    let mut d = PiDriver::new();
    let events = d.on_output(stdout(DIAGNOSTICS).as_bytes());
    let thrown = "Extension /tmp/pirec/agent/extensions/boom.ts failed on events:acc:boom: handler blew up";
    assert_eq!(
        notices(&events),
        [
            thrown,
            thrown,
            "Warning: Could not restore model anthropic/claude-retired-1. Using anthropic/claude-opus-5-5",
            thrown,
            "Error: Failed to load extension \"/tmp/pirec/agent/extensions/broken.ts\": \
                 Failed to load extension: cannot load",
        ]
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Unrecognized { .. })),
        "{events:?}"
    );
}

#[test]
fn stderr_lines_lose_colour_codes_and_blank_lines_are_skipped() {
    let mut d = PiDriver::new();
    let events = d.on_output(b"\x1b[33mWarning: Could not restore model a/b. Using c/d\x1b[39m\n\n  \n");
    assert_eq!(
        notices(&events),
        ["Warning: Could not restore model a/b. Using c/d"]
    );
    assert_eq!(events.len(), 1, "{events:?}");
}

#[test]
fn stderr_lines_lose_lone_escapes_and_a_trailing_escape() {
    assert_eq!(strip_ansi("\x1bcReset\x1b[1;31m!\x1b[0m"), "Reset!");
    assert_eq!(strip_ansi("cut off\x1b"), "cut off");
    assert_eq!(strip_ansi("cut off\x1b[31"), "cut off");
    let mut d = PiDriver::new();
    // A line of nothing but colour codes is blank.
    let events = d.on_output(b"\x1b[33m\x1b[39m\nnot json {\n");
    assert_eq!(notices(&events), ["not json {"]);
    assert_eq!(events.len(), 1, "{events:?}");
}

#[test]
fn extension_error_names_whichever_of_path_and_event_it_has() {
    let mut d = PiDriver::new();
    let events = d.on_output(
        b"{\"type\":\"extension_error\",\"extensionPath\":\"/x/a.ts\",\"error\":\"boom\"}\n\
              {\"type\":\"extension_error\",\"event\":\"session_start\",\"error\":\"\"}\n\
              {\"type\":\"extension_error\",\"extensionPath\":\"\",\"event\":\"\"}\n",
    );
    assert_eq!(
        notices(&events),
        [
            "Extension /x/a.ts failed: boom",
            "Extension failed on session_start: unknown error",
            "Extension failed: unknown error",
        ]
    );
}

#[test]
fn extension_error_without_details_still_says_what_failed() {
    let mut d = PiDriver::new();
    let events = d.on_output(b"{\"type\":\"extension_error\",\"error\":\"boom\"}\n");
    assert_eq!(notices(&events), ["Extension failed: boom"]);
}

#[test]
fn handshake_fills_session_options_and_commands() {
    let mut d = PiDriver::new();
    let hs = sent(&d.handshake());
    assert_eq!(hs[0]["type"], "get_state");
    assert_eq!(hs[0]["id"], "acc-1");
    let events = d.on_output(stdout(HANDSHAKE).as_bytes());
    let Some(Event::SessionStarted { native_id, model, .. }) = events.first() else {
        panic!("expected SessionStarted, got {events:?}")
    };
    assert!(
        native_id.ends_with(".jsonl"),
        "session file is the resume id: {native_id}"
    );
    assert_eq!(model.as_deref(), Some("fake/fake-1"));
    assert_eq!(states(&events), [RunState::Idle]);
    let model = &d.options()[0];
    assert_eq!(model.values, ["fake/fake-1"]);
    assert_eq!(model.current.as_deref(), Some("fake/fake-1"));
    assert_eq!(d.options()[1].values, ["off"]);
    let names: Vec<_> = d.commands().iter().map(|c| c.name.as_str()).collect();
    assert!(names.contains(&"compact") && names.contains(&"mcp"), "{names:?}");
    for need in [
        "settings",
        "model",
        "thinking",
        "scoped-models",
        "login",
        "logout",
        "llama",
        "new",
        "resume",
        "name",
        "session",
        "tree",
        "fork",
        "clone",
        "compact",
        "import",
        "copy",
        "export",
        "share",
        "bug",
        "trust",
        "reload",
        "hotkeys",
        "changelog",
        "quit",
    ] {
        assert!(names.contains(&need), "missing built-in /{need} in {names:?}");
    }
    let hotkeys = d.commands().iter().find(|c| c.name == "hotkeys").unwrap();
    assert_eq!(hotkeys.exec, Exec::Terminal);
    let mcp = d.commands().iter().find(|c| c.name == "mcp").unwrap();
    assert_eq!(mcp.exec, Exec::Text);
}

#[test]
fn recorded_turn_with_extension_dialog() {
    let mut d = PiDriver::new();
    // Fed in small chunks to exercise framing across reads.
    let bytes = stdout(TURN).into_bytes();
    let mut events = Vec::new();
    for chunk in bytes.chunks(97) {
        events.extend(d.on_output(chunk));
    }
    assert!(
        !events.iter().any(|e| matches!(e, Event::Unrecognized { .. })),
        "{events:?}"
    );

    assert_eq!(
        states(&events),
        [
            RunState::Working { progress: None },
            RunState::Blocked {
                kind: BlockKind::Permission
            },
            RunState::Working { progress: None },
            RunState::Done,
        ]
    );
    let Some(Event::PermissionRequested { options, title, .. }) = events
        .iter()
        .find(|e| matches!(e, Event::PermissionRequested { .. }))
        .cloned()
    else {
        panic!("no permission request")
    };
    assert!(title.starts_with("Allow bash"));
    // Answered by the recorder (another client), so pi moving on resolves it.
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::PermissionResolved { .. }))
    );
    assert_eq!(
        options.iter().map(|o| o.label.as_str()).collect::<Vec<_>>(),
        ["Allow", "Block", "Cancel"]
    );

    let text: String = events
        .iter()
        .filter_map(|e| match e {
            Event::ItemDelta { id, text } if id.starts_with('m') => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text, "Listing.Done: hi");
    assert!(events.iter().any(|e| matches!(
        e,
        Event::ItemStarted { id, kind: ItemKind::CommandExecution, .. } if id == "call_1"
    )));
    let usage = events
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::Usage(u) => Some(u.clone()),
            _ => None,
        })
        .unwrap();
    // Same totals pi reports from get_session_stats at the end of the fixture.
    assert_eq!(usage.input_tokens, Some(230));
    assert_eq!(usage.output_tokens, Some(13));
    assert_eq!(usage.context_used, Some(133));
    assert_eq!(usage.context_window, Some(128_000));
    assert!(events.iter().any(|e| matches!(e, Event::TurnCompleted)));
}

#[test]
fn answers_dialogs_by_kind() {
    let mut d = PiDriver::new();
    d.on_output(
            b"{\"type\":\"extension_ui_request\",\"id\":\"s\",\"method\":\"select\",\"title\":\"t\",\"options\":[\"Allow\",\"Block\"]}\n\
              {\"type\":\"extension_ui_request\",\"id\":\"c\",\"method\":\"confirm\",\"title\":\"t\",\"message\":\"m\"}\n\
              {\"type\":\"extension_ui_request\",\"id\":\"i\",\"method\":\"input\",\"title\":\"Name?\"}\n\
              {\"type\":\"extension_ui_request\",\"id\":\"n\",\"method\":\"notify\",\"message\":\"x\"}\n",
        );
    let answer = |d: &mut PiDriver, r: &str, o: &str| {
        sent(
            &d.command(Command::AnswerPermission {
                request_id: r.into(),
                option_id: o.into(),
            })
            .unwrap(),
        )
        .remove(0)
    };
    assert_eq!(answer(&mut d, "s", "1")["value"], "Block");
    assert_eq!(answer(&mut d, "c", "yes")["confirmed"], true);
    assert_eq!(answer(&mut d, "i", "Ada")["value"], "Ada");
    // Answered dialogs and notifications are not pending.
    assert!(
        d.command(Command::AnswerPermission {
            request_id: "s".into(),
            option_id: "0".into()
        })
        .is_err()
    );
    assert!(
        d.command(Command::AnswerPermission {
            request_id: "n".into(),
            option_id: "0".into()
        })
        .is_err()
    );

    d.on_output(b"{\"type\":\"extension_ui_request\",\"id\":\"x\",\"method\":\"select\",\"title\":\"t\",\"options\":[\"A\"]}\n");
    assert_eq!(answer(&mut d, "x", CANCEL)["cancelled"], true);
}

#[test]
fn builtins_map_to_rpc_and_others_are_prompts() {
    let mut d = PiDriver::new();
    let one = |d: &mut PiDriver, text: &str| sent(&d.command(Command::prompt(text)).unwrap()).remove(0);
    assert_eq!(
        one(&mut d, "/compact keep the API notes")["customInstructions"],
        "keep the API notes"
    );
    assert_eq!(one(&mut d, "/name refactor")["type"], "set_session_name");
    let m = one(&mut d, "/model anthropic/claude-sonnet-4-5");
    assert_eq!(
        (m["provider"].as_str(), m["modelId"].as_str()),
        (Some("anthropic"), Some("claude-sonnet-4-5"))
    );
    assert_eq!(one(&mut d, "/thinking high")["level"], "high");
    let new = one(&mut d, "/new");
    assert_eq!(new["type"], "new_session");
    d.on_output(reply(&new["id"], "new_session", json!({ "cancelled": true })).as_bytes());
    // Extension, template and skill commands are expanded by pi itself.
    let p = one(&mut d, "/skill:review src");
    assert_eq!(
        (p["type"].as_str(), p["message"].as_str()),
        (Some("prompt"), Some("/skill:review src"))
    );
    assert!(p.get("streamingBehavior").is_none());

    d.on_output(b"{\"type\":\"agent_start\"}\n");
    assert_eq!(one(&mut d, "also check tests")["streamingBehavior"], "steer");
}

#[test]
fn prompts_with_images_carry_them_and_skip_builtins() {
    let mut d = PiDriver::new();
    let png = Attachment::from_bytes("image/png", b"PNG");
    let p = sent(
        &d.command(Command::Prompt {
            text: "what is this".into(),
            attachments: vec![png.clone()],
            synthetic: false,
        })
        .unwrap(),
    )
    .remove(0);
    assert_eq!(p["type"], "prompt");
    assert_eq!(p["message"], "what is this");
    assert_eq!(
        p["images"],
        json!([{ "type": "image", "data": "UE5H", "mimeType": "image/png" }])
    );
    // A slash command with an image is for the model, not an RPC.
    let c = sent(
        &d.command(Command::Prompt {
            text: "/compact".into(),
            attachments: vec![png],
            synthetic: false,
        })
        .unwrap(),
    )
    .remove(0);
    assert_eq!(c["type"], "prompt");
    assert_eq!(c["images"].as_array().unwrap().len(), 1);

    // pi echoes the user message; image-only shows as `[image]`.
    let events = d.on_output(
            br#"{"type":"message_start","message":{"role":"user","content":[{"type":"image","data":"UE5H","mimeType":"image/png"}]}}
"#,
        );
    assert!(events.contains(&Event::ItemDelta {
        id: "u1".into(),
        text: "[image]".into()
    }));
    let native = events
        .iter()
        .find_map(|e| match e {
            Event::ItemStarted { native, .. } => Some(native),
            _ => None,
        })
        .unwrap();
    assert_eq!(
        crate::image::refs_of(native),
        [crate::image::ImageRef::of_bytes(Some("image/png"), b"PNG")]
    );
}

#[test]
fn commands_map_to_rpc() {
    let mut d = PiDriver::new();
    let one = |d: &mut PiDriver, c: Command| sent(&d.command(c).unwrap()).remove(0)["type"].clone();
    assert_eq!(one(&mut d, Command::Interrupt), "abort");
    assert_eq!(one(&mut d, Command::Fork), "clone");
    assert_eq!(one(&mut d, Command::Shell { command: "ls".into() }), "bash");
    assert_eq!(
        one(
            &mut d,
            Command::SetOption {
                id: OptionId::Effort,
                value: "high".into()
            }
        ),
        "set_thinking_level"
    );
    assert!(matches!(
        d.command(Command::Review),
        Err(DriverError::Unsupported { .. })
    ));
    assert!(
        d.command(Command::SetOption {
            id: OptionId::Model,
            value: "nomodel".into()
        })
        .is_err()
    );
}

#[test]
fn recorded_command_responses() {
    let mut d = PiDriver::new();
    // Mirror what the recorder sent: ids a..g. set_thinking_level is "c".
    d.pending.insert("c".into(), Pending::SetThinking("high".into()));
    let events = d.on_output(stdout(COMMANDS).as_bytes());
    let failed: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::Notice { message } => message.split(' ').next(),
            _ => None,
        })
        .collect();
    assert_eq!(failed, ["set_model", "compact"]);
    assert_eq!(d.options()[1].current.as_deref(), Some("high"));
    // The shell command streamed "x" and completed.
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ItemDelta { id, text } if id == "bash-e" && text == "x"))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ItemCompleted { id, .. } if id == "bash-e"))
    );
    // Manual compaction outside a run returns to idle.
    assert!(states(&events).contains(&RunState::Idle));
}

#[test]
fn session_name_is_the_title() {
    let mut d = PiDriver::new();
    let _ = d
        .command(Command::Rename {
            name: "auth fix".into(),
        })
        .unwrap();
    assert!(
        d.on_output(
            b"{\"id\":\"acc-1\",\"type\":\"response\",\"command\":\"set_session_name\",\"success\":true}\n"
        )
        .is_empty()
    );
    let next = sent(&d.poll_transmit());
    assert_eq!(next[0]["type"], "get_state");
    let state = "{\"id\":\"acc-2\",\"type\":\"response\",\"command\":\"get_state\",\"success\":true,\"data\":{\"sessionId\":\"s1\",\"sessionName\":\"auth fix\",\"isStreaming\":false}}\n";
    let events = d.on_output(state.as_bytes());
    assert!(events.contains(&Event::TitleChanged {
        title: "auth fix".into()
    }));
    // Reported once, not on every state refresh.
    let events = d.on_output(state.replace("acc-2", "acc-3").as_bytes());
    assert!(!events.iter().any(|e| matches!(e, Event::TitleChanged { .. })));
}

#[test]
fn session_switch_refreshes_state() {
    let mut d = PiDriver::new();
    let _ = d.command(Command::New).unwrap();
    assert!(d
            .on_output(b"{\"id\":\"acc-1\",\"type\":\"response\",\"command\":\"new_session\",\"success\":true,\"data\":{\"cancelled\":false}}\n")
            .is_empty());
    let next = sent(&d.poll_transmit());
    assert_eq!(next[0]["type"], "get_state");
    assert!(d.poll_transmit().is_empty());
    let events = d.on_output(b"{\"id\":\"acc-2\",\"type\":\"response\",\"command\":\"get_state\",\"success\":true,\"data\":{\"sessionId\":\"s2\",\"thinkingLevel\":\"off\",\"isStreaming\":false}}\n");
    assert!(matches!(&events[0], Event::SessionStarted { native_id, .. } if native_id == "s2"));
}

#[test]
fn error_stop_ends_in_error_state() {
    let mut d = PiDriver::new();
    let events = d.on_output(
            b"{\"type\":\"agent_start\"}\n\
              {\"type\":\"message_start\",\"message\":{\"role\":\"assistant\",\"content\":[]}}\n\
              {\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"content\":[],\"stopReason\":\"error\",\"errorMessage\":\"429 rate limited\\nretry later\"}}\n\
              {\"type\":\"agent_settled\",\"aborted\":false}\n",
        );
    let last = events.iter().rev().find_map(|e| match e {
        Event::StateChanged(s) => Some(s.clone()),
        _ => None,
    });
    let last = last.unwrap();
    assert_eq!(last.state, RunState::Error);
    assert_eq!(last.message.as_deref(), Some("429 rate limited"));
}

#[test]
fn length_stop_is_a_notice_not_an_error() {
    let mut d = PiDriver::new();
    let events = d.on_output(
            b"{\"type\":\"agent_start\"}\n\
              {\"type\":\"message_start\",\"message\":{\"role\":\"assistant\",\"content\":[]}}\n\
              {\"type\":\"message_end\",\"message\":{\"role\":\"assistant\",\"content\":[],\"stopReason\":\"length\"}}\n\
              {\"type\":\"agent_settled\",\"aborted\":false}\n",
        );
    assert!(events.iter().any(|e| matches!(e,
            Event::Notice { message } if message.contains("output limit"))));
    assert_eq!(states(&events).last(), Some(&RunState::Done));
}

/// pi 1.3 fails a call whose arguments were malformed JSON before running
/// it, with the parse error (pi-ai's `argumentsError`) as its result.
#[test]
fn malformed_arguments_show_on_the_failed_call() {
    use crate::event::ItemStatus;
    use crate::item::ItemDetail;
    let mut d = PiDriver::new();
    let events = d.on_output(
            br#"{"type":"tool_execution_start","toolCallId":"c1","toolName":"read","args":{"path":"a"}}
{"type":"tool_execution_end","toolCallId":"c1","toolName":"read","result":{"content":[{"type":"text","text":"Invalid arguments for tool \"read\": Unexpected end of JSON input"}],"details":{}},"isError":true}
"#,
        );
    let Some(Event::ItemCompleted {
        status,
        detail: ItemDetail::Tool { output, .. },
        ..
    }) = events.last()
    else {
        panic!("{events:?}")
    };
    assert_eq!(*status, ItemStatus::Failed);
    assert!(
        output
            .as_deref()
            .is_some_and(|o| o.ends_with("Unexpected end of JSON input"))
    );
}

/// Synthetic (pi isn't recorded with pi-subagents): an `async: true`
/// launch, the turn ending while it runs, then pi-subagents' idle wake —
/// the `subagent-notify` custom message and a steered prompt that starts
/// a second run. Shapes from pi's `agent-session.ts` and pi-subagents'
/// `async-execution.ts`/`notify.ts`.
const ASYNC_SUBAGENT: &str = r#"{"type":"agent_start"}
{"type":"tool_execution_start","toolCallId":"call_1","toolName":"subagent","args":{"agent":"scout","task":"Map the repo","async":true}}
{"type":"tool_execution_end","toolCallId":"call_1","toolName":"subagent","result":{"content":[{"type":"text","text":"Async: scout [run-7]"}],"details":{"mode":"single","runId":"run-7","results":[],"asyncId":"run-7"}},"isError":false}
{"type":"agent_settled","aborted":false}
{"type":"message_start","message":{"role":"custom","customType":"subagent-notify","content":"scout completed: 12 files","display":false,"details":{"runs":[{"agent":"scout","status":"completed","source":"async","runId":"run-7"}]}}}
{"type":"message_end","message":{"role":"custom","customType":"subagent-notify","content":"scout completed: 12 files","display":false,"details":{"runs":[{"agent":"scout","status":"completed","source":"async","runId":"run-7"}]}}}
{"type":"agent_start"}
{"type":"agent_settled","aborted":false}
"#;

#[test]
fn a_run_left_waiting_on_an_async_subagent_is_not_done() {
    use crate::item::ItemDetail;
    use crate::transcript::{ItemStatus, Transcript as Items};
    let mut d = PiDriver::new();
    let mut t = Items::new();
    let mut states = Vec::new();
    let mut while_waiting = None;
    for line in ASYNC_SUBAGENT.split_inclusive('\n') {
        for e in d.on_output(line.as_bytes()) {
            t.settle(&e);
            t.apply(&e);
            if let Event::StateChanged(s) = &e {
                states.push(s.state.clone());
                if s.state == RunState::Waiting {
                    while_waiting = t.get("call_1").map(|i| (i.status, i.detail.clone()));
                }
            }
        }
    }
    assert_eq!(
        states,
        [
            RunState::Working { progress: None },
            RunState::Waiting,
            RunState::Working { progress: None },
            RunState::Done,
        ]
    );
    let (status, detail) = while_waiting.unwrap();
    assert_eq!(status, ItemStatus::Running);
    assert!(matches!(detail, ItemDetail::Subagent { status: Some(s), .. } if s == "running"));
    let item = t.get("call_1").unwrap();
    assert_eq!(item.status, ItemStatus::Completed);
    let ItemDetail::Subagent { status, output, .. } = &item.detail else {
        panic!()
    };
    assert_eq!(status.as_deref(), Some("completed"));
    assert_eq!(output.as_deref(), Some("scout completed: 12 files"));
}

fn invoke(d: &mut PiDriver, name: &str, args: &str) -> Result<Vec<Value>, DriverError> {
    d.command(Command::Invoke {
        name: name.into(),
        args: args.into(),
    })
    .map(|b| sent(&b))
}

fn reply(id: &Value, command: &str, data: Value) -> String {
    format!(
        "{}\n",
        json!({ "type": "response", "id": id, "command": command, "success": true, "data": data })
    )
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
fn pickers_never_reach_the_model_without_a_value() {
    let mut d = PiDriver::new();
    let model = d.commands().iter().find(|c| c.name == "model").unwrap();
    assert_eq!(model.input, CommandInput::Option { id: OptionId::Model });
    assert!(matches!(
        invoke(&mut d, "model", ""),
        Err(DriverError::MissingArgument(_))
    ));
    assert!(matches!(
        invoke(&mut d, "thinking", ""),
        Err(DriverError::MissingArgument(_))
    ));
    assert_eq!(
        invoke(&mut d, "thinking", "high").unwrap()[0]["type"],
        "set_thinking_level"
    );
}

#[test]
fn session_and_fork_panels() {
    let mut d = PiDriver::new();
    let req = invoke(&mut d, "session", "").unwrap();
    assert_eq!(req[0]["type"], "get_session_stats");
    let events = d.on_output(
            reply(
                &req[0]["id"],
                "get_session_stats",
                json!({ "sessionId": "abc", "userMessages": 2, "tokens": { "input": 10, "output": 5 }, "cost": 0.5 }),
            )
            .as_bytes(),
        );
    let rows = &panel(&events).sections[0].rows;
    assert_eq!(rows[0].value.as_deref(), Some("abc"));
    assert!(
        rows.iter()
            .any(|r| r.label == "Cost" && r.value.as_deref() == Some("$0.5000"))
    );
    // The stats still update usage.
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Usage(u) if u.input_tokens == Some(10)))
    );

    let req = invoke(&mut d, "fork", "").unwrap();
    assert_eq!(req[0]["type"], "get_fork_messages");
    let events = d.on_output(
        reply(
            &req[0]["id"],
            "get_fork_messages",
            json!({ "messages": [{ "entryId": "e1", "text": "First prompt\nmore" }] }),
        )
        .as_bytes(),
    );
    let row = &panel(&events).sections[0].rows[0];
    assert_eq!(row.label, "First prompt");
    assert_eq!(row.actions[0].args, "e1");
    let fork = invoke(&mut d, "fork", "e1").unwrap();
    assert_eq!(fork[0]["type"], "fork");
    assert_eq!(fork[0]["entryId"], "e1");
}

#[test]
fn settings_panel_toggles_and_refreshes() {
    let mut d = PiDriver::new();
    let req = invoke(&mut d, "settings", "").unwrap();
    let events = d.on_output(
        reply(
            &req[0]["id"],
            "get_state",
            json!({ "autoCompactionEnabled": true, "steeringMode": "all", "followUpMode": "one-at-a-time" }),
        )
        .as_bytes(),
    );
    let rows = &panel(&events).sections[0].rows;
    assert_eq!(rows[0].actions[0].args, "auto-compaction off");
    assert_eq!(rows[1].actions[0].args, "steering one-at-a-time");
    assert_eq!(rows[2].actions[0].args, "follow-up all");

    let set = invoke(&mut d, "settings", "auto-compaction off").unwrap();
    assert_eq!(set[0]["type"], "set_auto_compaction");
    assert_eq!(set[0]["enabled"], false);
    d.on_output(reply(&set[0]["id"], "set_auto_compaction", Value::Null).as_bytes());
    assert_eq!(sent(&d.poll_transmit())[0]["type"], "get_state");
}

#[test]
fn prompts_wait_until_clone_and_get_state_finish() {
    let mut d = PiDriver::new();
    let clone = sent(&d.command(Command::Fork).unwrap());
    assert_eq!(clone[0]["type"], "clone");

    // A prompt sent before `clone` settles is queued rather than racing it.
    assert!(d.command(Command::prompt("after fork")).unwrap().is_empty());

    // `clone` succeeds and requests `get_state`; the prompt still waits.
    d.on_output(reply(&clone[0]["id"], "clone", json!({ "cancelled": false })).as_bytes());
    let follow = sent(&d.poll_transmit());
    assert_eq!(follow.len(), 1);
    assert_eq!(follow[0]["type"], "get_state");

    // Once `get_state` reports the new session, the queued prompt flushes.
    let events = d.on_output(
        reply(
            &follow[0]["id"],
            "get_state",
            json!({ "sessionId": "s2", "isStreaming": false }),
        )
        .as_bytes(),
    );
    assert!(events.iter().any(|e| matches!(
        e,
        Event::SessionStarted { native_id, .. } if native_id == "s2"
    )));
    let flushed = sent(&d.poll_transmit());
    assert_eq!(flushed.len(), 1);
    assert_eq!(flushed[0]["type"], "prompt");
    assert_eq!(flushed[0]["message"], "after fork");

    // A cancelled `new_session` flushes queued prompts onto the current session.
    let new = sent(&d.command(Command::New).unwrap());
    assert!(d.command(Command::prompt("still here")).unwrap().is_empty());
    d.on_output(reply(&new[0]["id"], "new_session", json!({ "cancelled": true })).as_bytes());
    let flushed = sent(&d.poll_transmit());
    assert_eq!(flushed.len(), 1);
    assert_eq!(flushed[0]["type"], "prompt");
    assert_eq!(flushed[0]["message"], "still here");
}
