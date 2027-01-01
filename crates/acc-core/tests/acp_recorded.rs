//! Replays real ACP sessions recorded from Copilot CLI 1.0.95 and opencode
//! 1.18.35 (`acc acp` against a local mock model) and Cursor Agent 2026.10.01
//! (its own default model; 2026.11.05 adds a subagent turn), each one shell tool call that needs approval,
//! and Antigravity CLI 1.5.25 (see [`AGY_OUT`]; and its auto review escalating a call, [`AGY_REVIEW_OUT`]), Grok Build 2.0.21, which replaced the Cursor
//! CLI, signed out (see [`GROK_OUT`]), and a steered turn on Copilot CLI 1.0.127 and
//! Antigravity CLI 1.5.31 (see [`COPILOT_STEER_OUT`]), and Copilot 1.0.127 marking read-only shell commands (see [`COPILOT_READONLY_OUT`]). `*.out.ndjson` is what the agent wrote, `*.in.ndjson` what
//! ACC wrote back. Paths and request ids (their tags, and the `-prompt`
//! that ends a prompt's) were normalized after recording.
#![cfg(feature = "drivers")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use acc_core::Harness;
use acc_core::acp::{AcpConfig, AcpDriver, Start};
use acc_core::command::{Attachment, Command, OptionId};
use acc_core::driver::Driver;
use acc_core::event::{Approval, ApprovedBy, Event, ItemKind};
use acc_core::state::{BlockKind, RunState};
use serde_json::Value;

const COPILOT_OUT: &str = include_str!("fixtures/acp/copilot-1.0.95.out.ndjson");
const COPILOT_IN: &str = include_str!("fixtures/acp/copilot-1.0.95.in.ndjson");
const OPENCODE_OUT: &str = include_str!("fixtures/acp/opencode-1.18.35.out.ndjson");
const OPENCODE_IN: &str = include_str!("fixtures/acp/opencode-1.18.35.in.ndjson");
const CURSOR_OUT: &str = include_str!("fixtures/acp/cursor-2026.10.01.out.ndjson");
const CURSOR_NEW_OUT: &str = include_str!("fixtures/acp/cursor-2026.11.05.out.ndjson");
const CURSOR_IN: &str = include_str!("fixtures/acp/cursor-2026.10.01.in.ndjson");
const AGY_REVIEW_OUT: &str = include_str!("fixtures/acp/antigravity-1.5.25-autoreview.out.ndjson");
const AGY_REVIEW_IN: &str = include_str!("fixtures/acp/antigravity-1.5.25-autoreview.in.ndjson");
/// Grok Build 2.0.21 started as acc starts Cursor (`agent acp`), signed out:
/// `session/new` asks for its `grok.com` login ("Sign in with Cursor").
const GROK_OUT: &str = include_str!("fixtures/acp/cursor-grok-2.0.21-auth.out.ndjson");
const GROK_IN: &str = include_str!("fixtures/acp/cursor-grok-2.0.21-auth.in.ndjson");

const PROMPT: &str = "Run echo acc-live-test";

fn json_lines(s: &str) -> Vec<Value> {
    s.lines()
        .map(|l| {
            let mut v: Value = serde_json::from_str(l).unwrap();
            // The crate version changes; the recording's doesn't matter.
            if let Some(info) = v.pointer_mut("/params/clientInfo/version") {
                *info = Value::Null;
            }
            // Capabilities added since the recording (compaction updates,
            // form elicitation, plan operations, subagent sessions) don't change these turns.
            if let Some(caps) = v.pointer_mut("/params/clientCapabilities") {
                for (path, key) in [
                    ("", "elicitation"),
                    ("", "plan"),
                    ("", "subagents"),
                    ("/session", "compaction"),
                ] {
                    if let Some(o) = caps.pointer_mut(path).and_then(Value::as_object_mut) {
                        o.remove(key);
                    }
                }
            }
            v
        })
        .collect()
}

fn states(events: &[Event]) -> Vec<RunState> {
    let mut out: Vec<RunState> = Vec::new();
    for e in events {
        if let Event::StateChanged(s) = e {
            out.push(s.state.clone());
        }
    }
    out
}

/// Drives the agent output line by line, issuing the same commands the
/// recording client did, and returns the events and the bytes written.
fn replay_as_launcher(harness: Harness, out_log: &str) -> (Vec<Event>, Vec<u8>) {
    let mut d = AcpDriver::new(harness, AcpConfig::new("/home/v/proj", Start::New));
    let mut written = d.handshake();
    let mut events = Vec::new();
    for line in out_log.split_inclusive('\n') {
        // Feed in small pieces, as a slow SSH channel would deliver it.
        for piece in line.as_bytes().chunks(97) {
            for ev in d.on_output(piece) {
                match &ev {
                    Event::SessionStarted { .. } => {
                        written.extend(d.poll_transmit());
                        written.extend(d.command(Command::prompt(PROMPT)).unwrap());
                    }
                    Event::PermissionRequested {
                        request_id, options, ..
                    } => {
                        written.extend(d.poll_transmit());
                        written.extend(
                            d.command(Command::AnswerPermission {
                                request_id: request_id.clone(),
                                option_id: options[0].id.clone(),
                            })
                            .unwrap(),
                        );
                    }
                    _ => {}
                }
                events.push(ev);
            }
            written.extend(d.poll_transmit());
        }
    }
    (events, written)
}

fn check_turn(harness: Harness, out_log: &str, in_log: &str, approve: &str) -> Vec<Event> {
    let (events, written) = replay_as_launcher(harness, out_log);
    assert_eq!(
        json_lines(std::str::from_utf8(&written).unwrap()),
        json_lines(in_log),
        "ACC must write exactly what the agent accepted"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Unrecognized { .. })),
        "{events:#?}"
    );
    assert_eq!(
        states(&events),
        [
            RunState::Idle,
            RunState::Working { progress: None },
            RunState::Blocked {
                kind: BlockKind::Permission
            },
            RunState::Working { progress: None },
            RunState::Done,
        ]
    );
    let perm = events.iter().find_map(|e| match e {
        Event::PermissionRequested { options, .. } => Some(options[0].id.as_str()),
        _ => None,
    });
    assert_eq!(perm, Some(approve));
    assert!(events.iter().any(|e| matches!(
        e,
        Event::ItemStarted {
            kind: ItemKind::CommandExecution,
            ..
        }
    )));
    assert!(events.iter().any(|e| matches!(e,
        Event::ItemCompleted { native, .. } if native["status"] == "completed")));
    assert_eq!(events.last(), Some(&Event::TurnCompleted));
    events
}

/// The last name the agent gave the session.
fn title(events: &[Event]) -> Option<&str> {
    events.iter().rev().find_map(|e| match e {
        Event::TitleChanged { title } => Some(title.as_str()),
        _ => None,
    })
}

/// The mock model's reply and usage report.
fn check_mock_reply(events: &[Event]) {
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::ItemDelta { text, .. } if text == "All done."))
    );
    assert!(
        events
            .iter()
            .any(|e| matches!(e, Event::Usage(u) if u.output_tokens.is_some()))
    );
}

#[test]
fn copilot_turn_with_approval() {
    let events = check_turn(Harness::Copilot, COPILOT_OUT, COPILOT_IN, "allow_once");
    check_mock_reply(&events);
    assert_eq!(title(&events), Some("Run echo acc-live-test"));
}

#[test]
fn opencode_turn_with_approval() {
    check_mock_reply(&check_turn(Harness::Opencode, OPENCODE_OUT, OPENCODE_IN, "once"));
}

#[test]
fn cursor_turn_with_approval() {
    let events = check_turn(Harness::Cursor, CURSOR_OUT, CURSOR_IN, "allow-once");
    let reply: String = events
        .iter()
        .filter_map(|e| match e {
            Event::ItemDelta { id, text } if id == "item-4" => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(reply, "`acc-live-test`");
    // Cursor reports no usage in ACP.
    assert!(!events.iter().any(|e| matches!(e, Event::Usage(_))));
    assert_eq!(title(&events), Some("Echo Live Test"));
}

/// Cursor Agent 2026.11.05, two turns in one session: a shell call approved
/// with `allow-once`, then a `Task` subagent call, which Cursor also announces
/// with a `cursor/task` request that ACC answers with "method not found".
#[test]
fn cursor_2026_11_05_turns_with_approval_and_subagent() {
    let mut d = AcpDriver::new(Harness::Cursor, AcpConfig::new("/home/v/proj", Start::New));
    d.handshake();
    let mut events = Vec::new();
    let mut written = Vec::new();
    let mut turns = 0;
    for line in CURSOR_NEW_OUT.split_inclusive('\n') {
        for ev in d.on_output(line.as_bytes()) {
            match &ev {
                Event::SessionStarted { .. } => {
                    d.poll_transmit();
                    d.command(Command::prompt(PROMPT)).unwrap();
                }
                Event::PermissionRequested {
                    request_id, options, ..
                } => {
                    d.poll_transmit();
                    d.command(Command::AnswerPermission {
                        request_id: request_id.clone(),
                        option_id: options[0].id.clone(),
                    })
                    .unwrap();
                }
                Event::TurnCompleted => {
                    turns += 1;
                    if turns == 1 {
                        d.command(Command::prompt("Use a subagent to list the files"))
                            .unwrap();
                    }
                }
                _ => {}
            }
            events.push(ev);
        }
        written.extend(d.poll_transmit());
    }
    assert_eq!(turns, 2);
    assert!(
        !events.iter().any(|e| matches!(e, Event::Unrecognized { .. })),
        "{events:#?}"
    );
    assert_eq!(states(&events).last(), Some(&RunState::Done));
    assert_eq!(title(&events), Some("Echo Live Test"));
    let perms: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::PermissionRequested { options, .. } => Some(options[0].id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(perms, ["allow-once"]);
    assert!(events.iter().any(|e| matches!(e,
        Event::Native { kind, .. } if kind == "cursor/task")));
    let written = String::from_utf8(written).unwrap();
    assert!(written.contains("cursor/task is not supported by ACC"));
    // The `Task` call is a subagent item, not a plain tool call.
    assert!(events.iter().any(|e| matches!(e,
        Event::ItemStarted { kind: ItemKind::Subagent, id, .. } if id.starts_with("call-307864fe"))));
}

/// Antigravity CLI 1.5.25 in `accept-edits` mode: it advertises
/// `_meta.antigravity.autoReview` in `initialize`, escalates a shell call
/// (the `tool_call_update` before the request and the request itself say
/// `decision: "escalated"`), and ACC reports who decides it.
#[test]
fn antigravity_auto_review_escalation() {
    let mut d = AcpDriver::new(Harness::Antigravity, AcpConfig::new("/home/v/proj", Start::New));
    let mut written = d.handshake();
    let mut events = Vec::new();
    for line in AGY_REVIEW_OUT.split_inclusive('\n') {
        for ev in d.on_output(line.as_bytes()) {
            match &ev {
                Event::SessionStarted { .. } => {
                    written.extend(d.poll_transmit());
                    let mode = Command::SetOption {
                        id: OptionId::Mode,
                        value: "accept-edits".into(),
                    };
                    written.extend(d.command(mode).unwrap());
                    let prompt = "Run the shell command 'touch c.txt' with your command tool. \
                                  Do nothing else and reply in one word.";
                    written.extend(d.command(Command::prompt(prompt)).unwrap());
                }
                Event::PermissionRequested {
                    request_id, options, ..
                } => {
                    written.extend(d.poll_transmit());
                    let answer = Command::AnswerPermission {
                        request_id: request_id.clone(),
                        option_id: options[0].id.clone(),
                    };
                    written.extend(d.command(answer).unwrap());
                }
                _ => {}
            }
            events.push(ev);
        }
        written.extend(d.poll_transmit());
    }
    assert_eq!(
        json_lines(std::str::from_utf8(&written).unwrap()),
        json_lines(AGY_REVIEW_IN),
        "ACC must write exactly what the agent accepted"
    );
    let escalated = Approval {
        approved_by: ApprovedBy::User,
        trigger: Some("default_fallback".into()),
        mode: Some("accept-edits".into()),
    };
    let tool = "call_5838864953937064373";
    // Reported once for the item, though the request repeats it.
    let approvals: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::ItemApproval { id, approval } => Some((id.as_str(), approval)),
            _ => None,
        })
        .collect();
    assert_eq!(approvals, [(tool, &escalated)]);
    let request = events.iter().find_map(|e| match e {
        Event::PermissionRequested {
            item_id, approval, ..
        } => Some((item_id.as_deref(), approval.as_ref())),
        _ => None,
    });
    assert_eq!(request, Some((Some(tool), Some(&escalated))));
    // The item exists before its approval is reported.
    let started = events
        .iter()
        .position(|e| matches!(e, Event::ItemStarted { id, .. } if id == tool));
    let approved = events
        .iter()
        .position(|e| matches!(e, Event::ItemApproval { .. }));
    assert!(started < approved, "{events:#?}");
    assert_eq!(states(&events).last(), Some(&RunState::Done));
}

#[test]
fn grok_build_signed_out_blocks_on_auth() {
    let (events, written) = replay_as_launcher(Harness::Cursor, GROK_OUT);
    assert_eq!(
        json_lines(std::str::from_utf8(&written).unwrap()),
        json_lines(GROK_IN)
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Unrecognized { .. })),
        "{events:#?}"
    );
    assert_eq!(
        states(&events),
        [RunState::Blocked {
            kind: BlockKind::Auth
        }]
    );
    assert!(events.iter().any(|e| matches!(e,
        Event::StateChanged(s) if s.message.as_deref()
            == Some("Authentication required (methods: grok.com)"))));
    let mut d = AcpDriver::new(Harness::Cursor, AcpConfig::new("/home/v/proj", Start::New));
    d.handshake();
    d.on_output(GROK_OUT.as_bytes());
    assert_eq!(
        d.auth_methods()
            .iter()
            .map(|m| (m.id.as_str(), m.name.as_str()))
            .collect::<Vec<_>>(),
        [("grok.com", "Cursor")]
    );
}

#[test]
fn recorded_options_and_commands() {
    let mut d = AcpDriver::new(Harness::Copilot, AcpConfig::new("/home/v/proj", Start::New));
    d.handshake();
    d.on_output(COPILOT_OUT.as_bytes());
    let perm = d.options().iter().find(|o| o.id == OptionId::Permission).unwrap();
    assert_eq!(perm.values, ["on", "off"]);
    assert_eq!(perm.current.as_deref(), Some("off"));
    let mode = d.options().iter().find(|o| o.id == OptionId::Mode).unwrap();
    assert_eq!(mode.values.len(), 3);
    // Copilot's mode values are URLs; show their names.
    assert!(mode.current.as_deref().unwrap().starts_with("https://"));
    assert_eq!(mode.current_label(), Some("Agent"));
    assert!(d.commands().iter().any(|c| c.name == "compact"));
    assert_eq!(d.auth_methods()[0].id, "copilot-login");
    // Copilot names the login command to run in a terminal.
    let terminal = d.auth_methods()[0].terminal.as_ref().expect("terminal-auth hint");
    assert!(terminal.command.ends_with("/copilot"));
    assert_eq!(terminal.args, ["login"]);
    assert_eq!(terminal.label.as_deref(), Some("Copilot Login"));

    let mut d = AcpDriver::new(Harness::Opencode, AcpConfig::new("/home/v/proj", Start::New));
    d.handshake();
    d.on_output(OPENCODE_OUT.as_bytes());
    let model = d.options().iter().find(|o| o.id == OptionId::Model).unwrap();
    assert_eq!(model.current.as_deref(), Some("mock/mock-1"));
    let mode = d.options().iter().find(|o| o.id == OptionId::Mode).unwrap();
    assert_eq!(mode.values, ["build", "plan"]);
    assert!(d.commands().iter().any(|c| c.name == "review"));
}

/// A phone re-attaching to a detached agent replays the whole log written
/// while another client drove it, and ends up in the same place.
#[test]
fn attach_replays_another_clients_log() {
    for (harness, log) in [
        (Harness::Copilot, COPILOT_OUT),
        (Harness::Opencode, OPENCODE_OUT),
        (Harness::Cursor, CURSOR_OUT),
    ] {
        let mut cfg = AcpConfig::new("/home/v/proj", Start::Attach);
        cfg.client_tag = "phone-1".into();
        let mut d = AcpDriver::new(harness, cfg);
        assert!(d.handshake().is_empty());
        let events = d.on_output(log.as_bytes());
        assert!(d.session_id().is_some(), "{harness:?}");
        assert_eq!(states(&events).last(), Some(&RunState::Done), "{harness:?}");
        assert_eq!(events.last(), Some(&Event::TurnCompleted), "{harness:?}");
        assert!(
            d.poll_transmit().is_empty(),
            "an attached client only listens until asked"
        );
        // The permission was answered by the other client; nothing is pending here.
        assert!(
            d.command(Command::AnswerPermission {
                request_id: "0".into(),
                option_id: "once".into()
            })
            .is_err()
        );
        let next: Value = serde_json::from_slice(&d.command(Command::prompt("next")).unwrap()).unwrap();
        assert_eq!(next["id"], "phone-1-0-prompt");
        // Both recorded agents advertise `promptCapabilities.image`, which the
        // attaching client learned from the replayed `initialize` reply.
        let with_image = d
            .command(Command::Prompt {
                text: "and this?".into(),
                attachments: vec![Attachment::from_bytes("image/png", b"PNG")],
                synthetic: false,
            })
            .unwrap();
        let with_image: Value = serde_json::from_slice(&with_image).unwrap();
        assert_eq!(with_image["params"]["prompt"][1]["type"], "image");
        assert_eq!(with_image["params"]["prompt"][1]["mimeType"], "image/png");
    }
}

/// opencode 2.0.14 against a real model: one `subagent` call to the
/// `explore` agent, whose child session streams under the parent's session
/// id with `_meta["opencode/child-session"]`.
const OPENCODE_SUBAGENT: &str = include_str!("fixtures/acp/opencode-2.0.14-subagent.out.ndjson");

#[test]
fn opencode_subagent_and_its_child_session() {
    use acc_core::item::ItemDetail;
    use acc_core::transcript::Transcript;
    let mut d = AcpDriver::new(
        Harness::Opencode,
        AcpConfig::new("/tmp/acc-sub-spike", Start::Attach),
    );
    let mut t = Transcript::new();
    for line in OPENCODE_SUBAGENT.split_inclusive('\n') {
        for e in d.on_output(line.as_bytes()) {
            t.settle(&e);
            t.apply(&e);
        }
    }
    let subs: Vec<_> = t.subagents().collect();
    assert_eq!(subs.len(), 1, "{:?}", t.items());
    let sub = subs[0];
    let ItemDetail::Subagent {
        agent,
        description,
        prompt,
        child,
        status,
        output,
        ..
    } = sub.detail.clone()
    else {
        panic!("subagent detail")
    };
    assert_eq!(agent.as_deref(), Some("explore"));
    assert_eq!(description, "List directory files");
    assert!(prompt.unwrap().starts_with("List the files"));
    assert_eq!(child.as_deref(), Some("ses_ed041c0e2ffeOlPhTtPjxjVhMz"));
    assert_eq!(status.as_deref(), Some("completed"));
    assert!(output.unwrap().starts_with("Files in /tmp/acc-sub-spike"));

    let children: Vec<_> = t.children(&sub.id).map(|i| (i.kind, i.text.as_str())).collect();
    assert_eq!(children[0].0, ItemKind::ToolCall);
    assert_eq!(
        children[1],
        (
            ItemKind::AgentMessage,
            "Files in /tmp/acc-sub-spike:\n- main.rs\n- README.txt"
        )
    );
    // The main conversation's answer isn't the child's.
    assert!(
        t.top_level()
            .any(|i| i.kind == ItemKind::AgentMessage && i.text.starts_with("The subagent found"))
    );
    assert!(
        t.items()
            .iter()
            .all(|i| i.status != acc_core::transcript::ItemStatus::Running)
    );
}

/// opencode 2.3.2 against a real model: the prompt starts a `background:
/// true` shell and a background `subagent`, then the turn the subagent's
/// report wakes runs inside the prompt; after `end_turn` the finished shell
/// wakes another turn that asks for a permission and answers, and nothing
/// more arrives (the recording waited two minutes). Paths and request-id
/// tags normalized, model and command lists cut down.
const OPENCODE_BACKGROUND_OUT: &str = include_str!("fixtures/acp/opencode-2.3.2-background.out.ndjson");
const OPENCODE_BACKGROUND_IN: &str = include_str!("fixtures/acp/opencode-2.3.2-background.in.ndjson");
const OPENCODE_BACKGROUND_PROMPT: &str = "Do two things, then reply \"started\" and end your turn right away without waiting: (1) use the bash tool with background: true to run `sleep 20 && echo acc-bg-done`; (2) start one explore subagent that reads README.md and reports its first line. Do not wait for, poll or check on either. Later, each time you are woken (by the shell finishing or by the subagent report), run `echo acc-woken` with bash in the foreground, then reply with one short line.";

#[test]
fn opencode_turn_woken_after_end_turn_ends_with_silence() {
    use acc_core::acp::WOKEN_TURN_QUIET_MS as QUIET_MS;
    use acc_core::item::ItemDetail;
    use acc_core::live::{Session, SessionConfig};
    use acc_core::transcript::{ItemStatus, Transcript};

    let mut cfg = SessionConfig::new(Harness::Opencode, "/home/v/proj");
    cfg.model = Some("opencode/deepseek-v4.1-flash-free".into());
    let mut s = Session::new(cfg);
    let mut written = s.start();
    let mut events = Vec::new();
    let mut now = 1_000;
    for line in OPENCODE_BACKGROUND_OUT.split_inclusive('\n') {
        now += 10;
        let got = s.receive(line.as_bytes(), now);
        written.extend(got.transmit);
        for ev in got.events {
            match &ev {
                Event::SessionStarted { .. } => {
                    written.extend(s.send(Command::prompt(OPENCODE_BACKGROUND_PROMPT)).unwrap());
                }
                Event::PermissionRequested { request_id, .. } => {
                    assert_eq!(s.next_tick_ms(), None, "a pending permission isn't silence");
                    written.extend(
                        s.send(Command::AnswerPermission {
                            request_id: request_id.clone(),
                            option_id: "once".into(),
                        })
                        .unwrap(),
                    );
                    // The answer is the agent's to act on: no silence yet.
                    assert_eq!(s.next_tick_ms(), None);
                }
                _ => {}
            }
            events.push(ev);
        }
    }
    assert_eq!(
        json_lines(&String::from_utf8(written).unwrap()),
        json_lines(OPENCODE_BACKGROUND_IN),
        "ACC wrote what the recording client did"
    );

    // The prompt's turn ends while the subagent's item still runs; the
    // shell's turn after it reaches Blocked on its permission request.
    let end = events
        .iter()
        .position(|e| matches!(e, Event::TurnCompleted))
        .unwrap();
    assert_eq!(states(&events[..end]).last(), Some(&RunState::Waiting));
    assert_eq!(
        states(&events[end..]),
        vec![
            RunState::Working { progress: None },
            RunState::Blocked {
                kind: BlockKind::Permission
            },
            RunState::Working { progress: None },
        ]
    );
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, Event::TurnCompleted))
            .count(),
        1
    );

    // Nothing ends the woken turn but silence.
    let last = now;
    assert_eq!(s.next_tick_ms(), Some(last + QUIET_MS));
    assert!(s.tick(last + QUIET_MS - 1).is_empty());
    let quiet = s.tick(last + QUIET_MS);
    assert_eq!(states(&quiet), vec![RunState::Done]);
    assert!(matches!(quiet.last(), Some(Event::TurnCompleted)));
    assert_eq!(s.next_tick_ms(), None);
    assert!(s.tick(last + 10 * QUIET_MS).is_empty());

    let mut t = Transcript::new();
    for e in events.iter().chain(&quiet) {
        t.settle(e);
        t.apply(e);
    }
    let subs: Vec<_> = t.subagents().collect();
    assert_eq!(subs.len(), 1);
    let ItemDetail::Subagent {
        agent, child, output, ..
    } = subs[0].detail.clone()
    else {
        panic!("subagent detail")
    };
    assert_eq!(agent.as_deref(), Some("explore"));
    assert_eq!(child.as_deref(), Some("ses_deff84e1cffeX5FRxvs1Mncl8D"));
    // The child's last message is the report, not the launch notice.
    assert_eq!(
        output.as_deref(),
        Some("The first line of `/home/v/proj/README.md` is:\n\n`# demo`")
    );
    // The child's read and its message are under the subagent, not native.
    let children: Vec<_> = t.children(&subs[0].id).map(|i| i.kind).collect();
    assert_eq!(children, vec![ItemKind::ToolCall, ItemKind::AgentMessage]);
    assert!(t.items().iter().all(|i| i.status != ItemStatus::Running));
    assert!(
        t.top_level()
            .any(|i| i.text == "Background shell finished: acc-bg-done.")
    );
}

/// Antigravity CLI 1.5.25 (`acc acp antigravity`, recorded 2026-12-07 with
/// `toolPermission: "strict"` so every tool call asks): a shell call, a
/// two-hunk `edit_file`, an `ask_question` form, an `invoke_subagent` whose
/// child asks for a shell permission, a `run_workflow`, a background
/// `sleep 120` interrupted inside the still-open prompt, then `session/fork`
/// and a turn in the fork. Paths and request-id tags normalized, the
/// workflow skill's text cut.
const AGY_OUT: &str = include_str!("fixtures/acp/antigravity-1.5.25.out.ndjson");
const AGY_IN: &str = include_str!("fixtures/acp/antigravity-1.5.25.in.ndjson");
const AGY_PROMPTS: [&str; 6] = [
    "Run echo acc-live-test",
    "In notes.txt, replace the line alpha with ALPHA and the line omega with OMEGA. Make both changes in one single edit_file call with two separate edits. Do not run shell commands.",
    "Use your ask-user question tool to ask me which colour I prefer, with the options red and blue. Then reply with my answer and do nothing else.",
    "Start a subagent (use your subagent tool, not a shell) and tell it to run the shell command `echo from-subagent`. Wait for it and report what it printed.",
    "Use your run_workflow tool (not invoke_subagent, not a shell) to run a tiny workflow with one agent that replies with the word done. Report its result. If you have no run_workflow tool, say so.",
    "Run the shell command `sleep 120` and then tell me it finished.",
];

/// Replays [`AGY_OUT`] issuing what the recording client did: each prompt
/// after the turn before it, `allow` (or `blue`) to every request, the
/// interrupt where it was sent, then a fork and a prompt in it.
fn replay_agy() -> (Vec<Event>, Vec<u8>) {
    let mut d = AcpDriver::new(Harness::Antigravity, AcpConfig::new("/home/v/proj", Start::New));
    let mut written = d.handshake();
    let mut events = Vec::new();
    let (mut prompts, mut started, mut turns, mut interrupted) = (AGY_PROMPTS.iter(), 0, 0, false);
    for line in AGY_OUT.split_inclusive('\n') {
        if !interrupted && line.contains(r#""status":"failed""#) {
            interrupted = true;
            written.extend(d.command(Command::Interrupt).unwrap());
        }
        for ev in d.on_output(line.as_bytes()) {
            written.extend(d.poll_transmit());
            match &ev {
                Event::SessionStarted { .. } => {
                    started += 1;
                    let text: &str = if started == 1 {
                        prompts.next().unwrap()
                    } else {
                        "Reply with just the word pong"
                    };
                    written.extend(d.command(Command::prompt(text)).unwrap());
                }
                Event::PermissionRequested { request_id, kind, .. } => {
                    let option_id = match kind {
                        BlockKind::Question => acc_core::question::encode(&[vec!["blue".into()]]),
                        _ => "allow".into(),
                    };
                    written.extend(
                        d.command(Command::AnswerPermission {
                            request_id: request_id.clone(),
                            option_id,
                        })
                        .unwrap(),
                    );
                }
                Event::TurnCompleted => {
                    turns += 1;
                    match prompts.next() {
                        Some(text) => written.extend(d.command(Command::prompt(*text)).unwrap()),
                        None if turns == AGY_PROMPTS.len() => {
                            assert!(
                                d.command(Command::Rename {
                                    name: "acc fixture".into()
                                })
                                .is_err(),
                                "agy 1.5.25 advertises no session/set_title and no rename command"
                            );
                            written.extend(d.command(Command::Fork).unwrap());
                        }
                        None => {}
                    }
                }
                _ => {}
            }
            events.push(ev);
        }
        written.extend(d.poll_transmit());
    }
    (events, written)
}

#[test]
fn antigravity_turns_subagents_interrupt_and_fork() {
    use acc_core::item::ItemDetail;
    use acc_core::transcript::{ItemStatus, Transcript};

    let (events, written) = replay_agy();
    assert_eq!(
        json_lines(std::str::from_utf8(&written).unwrap()),
        json_lines(AGY_IN),
        "ACC wrote what the recording client did"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Unrecognized { .. })),
        "{events:#?}"
    );
    let perms: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::PermissionRequested {
                request_id,
                kind,
                item_id,
                detail,
                ..
            } => Some((request_id.as_str(), *kind, item_id.clone(), detail.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(perms.len(), 8);
    assert_eq!(perms[3].1, BlockKind::Question);

    // agy 1.5.22+ previews one diff per edit hunk: both reach the request.
    let Some(ItemDetail::FileChange { tool, files }) = &perms[2].3 else {
        panic!("edit permission detail: {:?}", perms[2].3)
    };
    assert_eq!(tool, "edit_file");
    let hunks: Vec<_> = files
        .iter()
        .map(|f| {
            assert_eq!(f.path, "/home/v/proj/notes.txt");
            f.hunks
                .iter()
                .flat_map(|h| h.lines.iter().map(|l| l.text.as_str()))
                .collect::<Vec<_>>()
        })
        .collect();
    assert_eq!(hunks, [["alpha", "ALPHA"], ["omega", "OMEGA"]]);

    // `invoke_subagent` and `run_workflow` are Subagent items.
    let started = |id: &str| {
        events.iter().find_map(|e| match e {
            Event::ItemStarted {
                id: i,
                kind,
                parent,
                detail,
                ..
            } if i == id => Some((*kind, parent.clone(), detail.clone())),
            _ => None,
        })
    };
    let (kind, _, detail) = started("call_5986146469825256178").unwrap();
    assert_eq!(kind, ItemKind::Subagent);
    let ItemDetail::Subagent {
        tool, agent, prompt, ..
    } = detail
    else {
        panic!("{detail:?}")
    };
    assert_eq!(tool, "invoke_subagent");
    assert_eq!(agent.as_deref(), Some("Command Runner"));
    assert!(
        prompt
            .unwrap()
            .starts_with("Run the shell command `echo from-subagent`")
    );
    let (kind, _, detail) = started("call_7160382525844964444").unwrap();
    assert_eq!(kind, ItemKind::Subagent);
    let ItemDetail::Subagent {
        tool, description, ..
    } = detail
    else {
        panic!("{detail:?}")
    };
    assert_eq!(tool, "run_workflow");
    assert_eq!(description, "Run a single agent that replies with the word done");

    // The subagent's own shell call (no `subagent_update`; its id carries the
    // child conversation) hangs under the subagent, and its permission
    // request names it and blocks the session.
    let child_call = "8eba5b91-cd2d-4730-ac82-6f90ba9ca6e2:call_8428059746895881074";
    let (kind, parent, _) = started(child_call).unwrap();
    assert_eq!(kind, ItemKind::CommandExecution);
    assert_eq!(parent.as_deref(), Some("call_5986146469825256178"));
    assert_eq!(perms[4].2.as_deref(), Some(child_call));
    let at = events
        .iter()
        .position(|e| matches!(e, Event::PermissionRequested { request_id, .. } if request_id == "5"))
        .unwrap();
    assert_eq!(
        states(&events[at..]).first(),
        Some(&RunState::Blocked {
            kind: BlockKind::Permission
        })
    );

    // The interrupt ends the turn `cancelled`; the cancelled call's late
    // report with its output doesn't start another one.
    let fork = events
        .iter()
        .position(|e| matches!(e, Event::SessionStarted { native_id, .. } if native_id == "57e9abb5-f36c-4c92-9c6c-716b5e927c91"))
        .unwrap();
    assert_eq!(states(&events[..fork]).last(), Some(&RunState::Idle));
    let late = events[..fork]
        .iter()
        .rev()
        .find_map(|e| match e {
            Event::ItemCompleted {
                id, status, detail, ..
            } if id == "call_5838678731821247053" => Some((*status, detail.clone())),
            _ => None,
        })
        .unwrap();
    assert_eq!(late.0, ItemStatus::Failed);
    assert!(
        matches!(late.1, ItemDetail::Command { ref output, .. } if output.starts_with("Command was terminated"))
    );
    // The fork's turn runs to the end.
    assert_eq!(
        states(&events[fork..]),
        [RunState::Working { progress: None }, RunState::Done]
    );

    let mut t = Transcript::new();
    for e in &events {
        t.settle(e);
        t.apply(e);
    }
    let subs: Vec<_> = t.subagents().map(|i| i.id.clone()).collect();
    assert_eq!(subs, ["call_5986146469825256178", "call_7160382525844964444"]);
    let children: Vec<_> = t.children(&subs[0]).map(|i| i.kind).collect();
    assert_eq!(children, [ItemKind::CommandExecution]);
    assert!(t.items().iter().all(|i| i.status != ItemStatus::Running));
}

const AGY_LOAD_OUT: &str = include_str!("fixtures/acp/antigravity-1.5.25-load.out.ndjson");
const AGY_LOAD_IN: &str = include_str!("fixtures/acp/antigravity-1.5.25-load.in.ndjson");

/// `acc acp antigravity --resume` on the session above: agy 1.5.15+ replays
/// the history, then answers `session/load`. The replayed subagent and
/// workflow calls are Subagent items too; the subagent's own calls aren't
/// part of the parent's history.
#[test]
fn antigravity_load_replays_then_replies() {
    let sid = "248af899-d429-4bb3-b1f3-c224d9a8ed81";
    let mut d = AcpDriver::new(
        Harness::Antigravity,
        AcpConfig::new(
            "/home/v/proj",
            Start::Resume {
                session_id: sid.into(),
            },
        ),
    );
    let mut written = d.handshake();
    let mut events = Vec::new();
    for line in AGY_LOAD_OUT.split_inclusive('\n') {
        events.extend(d.on_output(line.as_bytes()));
        written.extend(d.poll_transmit());
    }
    assert_eq!(
        json_lines(std::str::from_utf8(&written).unwrap()),
        json_lines(AGY_LOAD_IN)
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Unrecognized { .. })),
        "{events:#?}"
    );
    let started = events
        .iter()
        .position(|e| matches!(e, Event::SessionStarted { native_id, .. } if native_id == sid))
        .unwrap();
    let kinds = |kind: ItemKind| {
        events[..started]
            .iter()
            .filter(|e| matches!(e, Event::ItemStarted { kind: k, .. } if *k == kind))
            .count()
    };
    assert_eq!(kinds(ItemKind::UserMessage), 6);
    assert_eq!(kinds(ItemKind::Subagent), 2);
    assert_eq!(states(&events), [RunState::Idle]);
}

/// A prompt sent while a turn runs, recorded 2026-12-15 with `acc run`
/// against each agent's own model: the first prompt asks for a long list, the
/// second goes out once three message chunks have arrived. Copilot 1.0.125+
/// advertises `_meta.steering.supported`, so ACC sends `_session/steering`
/// (Copilot answers `injected`, recorded with an empty `HOME`). Antigravity
/// 1.5.31 advertises nothing and takes a second `session/prompt` into the
/// running turn: it answers the first at once with a bare `end_turn` (no
/// usage), and the second's reply ends the turn. Paths and request-id tags
/// normalized; agy's command list cut to its own commands (the recording
/// host's skills dropped).
const COPILOT_STEER_OUT: &str = include_str!("fixtures/acp/copilot-1.0.127-steer.out.ndjson");
const COPILOT_STEER_IN: &str = include_str!("fixtures/acp/copilot-1.0.127-steer.in.ndjson");
const AGY_STEER_OUT: &str = include_str!("fixtures/acp/antigravity-1.5.31-steer.out.ndjson");
const AGY_STEER_IN: &str = include_str!("fixtures/acp/antigravity-1.5.31-steer.in.ndjson");
const STEER_PROMPTS: [&str; 2] = [
    "Write the numbers from 1 to 200 as English words, one per line, in plain text. Do not use any tools.",
    "Change of plan: stop where you are and reply with only the word STEERED.",
];

/// Replays a steering recording: the first prompt once the session opens,
/// the second after the third `agent_message_chunk`, as the recording client
/// did. Checks ACC wrote what it did, and returns the events.
fn replay_steer(harness: Harness, out_log: &str, in_log: &str) -> Vec<Event> {
    let mut d = AcpDriver::new(harness, AcpConfig::new("/home/v/proj", Start::New));
    let mut written = d.handshake();
    let mut events = Vec::new();
    let mut chunks = 0;
    for line in out_log.split_inclusive('\n') {
        for ev in d.on_output(line.as_bytes()) {
            written.extend(d.poll_transmit());
            let started = matches!(ev, Event::SessionStarted { .. });
            events.push(ev);
            if started {
                written.extend(d.command(Command::prompt(STEER_PROMPTS[0])).unwrap());
                events.extend(d.take_events());
            }
        }
        written.extend(d.poll_transmit());
        if line.contains(r#""sessionUpdate":"agent_message_chunk""#) {
            chunks += 1;
            if chunks == 3 {
                written.extend(d.command(Command::prompt(STEER_PROMPTS[1])).unwrap());
                events.extend(d.take_events());
            }
        }
    }
    assert_eq!(
        json_lines(std::str::from_utf8(&written).unwrap()),
        json_lines(in_log),
        "ACC wrote what the recording client did"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Unrecognized { .. })),
        "{events:#?}"
    );
    events
}

/// A steered turn is one turn: both prompts show, it ends once, `Done`,
/// with the usage of the reply that ended it, and the answer to the steer.
fn check_steered_turn(events: &[Event], input_tokens: u64) {
    use acc_core::transcript::Transcript;

    assert_eq!(
        states(events),
        [
            RunState::Idle,
            RunState::Working { progress: None },
            RunState::Done
        ]
    );
    let ended = events
        .iter()
        .filter(|e| matches!(e, Event::TurnCompleted))
        .count();
    assert_eq!(ended, 1, "the steer belongs to the running turn");
    let usage: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            Event::Usage(u) => u.input_tokens,
            _ => None,
        })
        .collect();
    assert_eq!(usage, [input_tokens]);
    let mut t = Transcript::new();
    for e in events {
        t.apply(e);
    }
    let prompts: Vec<_> = t
        .items()
        .iter()
        .filter(|i| i.kind == ItemKind::UserMessage)
        .map(|i| i.text.as_str())
        .collect();
    assert_eq!(prompts, STEER_PROMPTS);
    let answer = t
        .items()
        .iter()
        .rfind(|i| i.kind == ItemKind::AgentMessage)
        .unwrap();
    assert!(answer.text.ends_with("STEERED"), "{:?}", answer.text);
}

#[test]
fn copilot_steers_a_running_turn() {
    let events = replay_steer(Harness::Copilot, COPILOT_STEER_OUT, COPILOT_STEER_IN);
    check_steered_turn(&events, 38095);
}

#[test]
fn antigravity_steers_a_running_turn_with_a_second_prompt() {
    let events = replay_steer(Harness::Antigravity, AGY_STEER_OUT, AGY_STEER_IN);
    check_steered_turn(&events, 5556);
}

/// Antigravity CLI 1.5.30 (recorded 2026-12-16, scratch settings with
/// `toolPermission: "strict"`) with one session MCP server, `weather`, a
/// stdio stub with a `get_forecast` tool. From 1.5.26 agy loads a
/// client's MCP tools lazily: the model calls them through `call_mcp_tool`
/// (input `ServerName`, `ToolName`, `Arguments`; ACP kind `execute`), which
/// asks for a permission like any other tool. Paths normalized.
const AGY_MCP_OUT: &str = include_str!("fixtures/acp/antigravity-1.5.30-mcp.out.ndjson");
const AGY_MCP_IN: &str = include_str!("fixtures/acp/antigravity-1.5.30-mcp.in.ndjson");

#[test]
fn antigravity_lazy_mcp_call_is_the_servers_tool() {
    use acc_core::item::{ItemDetail, ToolKind};
    use acc_core::policy::{Decision, Policy, Request, Rule};
    use acc_core::session::SessionMcpServer;

    let prompt = "Use the get_forecast tool of the weather MCP server to get the forecast for Oslo, then tell me what it said. Do not use any other tool.";
    let mut cfg = AcpConfig::new("/home/v/proj", Start::New);
    cfg.mcp_servers = vec![SessionMcpServer {
        name: "weather".into(),
        command: "python3".into(),
        args: vec!["-I".into(), "/home/v/weather_mcp.py".into()],
        env: Default::default(),
        url: None,
        headers: Default::default(),
    }];
    let mut d = AcpDriver::new(Harness::Antigravity, cfg);
    let mut written = d.handshake();
    let mut events = Vec::new();
    for line in AGY_MCP_OUT.split_inclusive('\n') {
        for ev in d.on_output(line.as_bytes()) {
            written.extend(d.poll_transmit());
            match &ev {
                Event::SessionStarted { .. } => written.extend(d.command(Command::prompt(prompt)).unwrap()),
                Event::PermissionRequested { request_id, .. } => written.extend(
                    d.command(Command::AnswerPermission {
                        request_id: request_id.clone(),
                        option_id: "allow".into(),
                    })
                    .unwrap(),
                ),
                _ => {}
            }
            events.push(ev);
        }
        written.extend(d.poll_transmit());
    }
    assert_eq!(
        json_lines(std::str::from_utf8(&written).unwrap()),
        json_lines(AGY_MCP_IN),
        "ACC wrote what the recording client did"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Unrecognized { .. })),
        "{events:#?}"
    );

    let is_forecast = |detail: &ItemDetail| {
        matches!(detail, ItemDetail::Tool { tool, kind: ToolKind::Mcp, input, .. }
            if tool == "mcp__weather__get_forecast" && input == &serde_json::json!({"city": "Oslo"}))
    };
    // Every frame of the call is the server's tool, never a shell command.
    let mut tool_frames = 0;
    for e in &events {
        let detail = match e {
            Event::ItemStarted { kind, detail, .. } => {
                assert!(matches!(
                    kind,
                    ItemKind::ToolCall | ItemKind::AgentMessage | ItemKind::Reasoning | ItemKind::UserMessage
                ));
                detail
            }
            Event::ItemUpdated { detail, .. } | Event::ItemCompleted { detail, .. } => detail,
            _ => continue,
        };
        if !matches!(detail, ItemDetail::Text) {
            assert!(is_forecast(detail), "{detail:#?}");
            tool_frames += 1;
        }
    }
    assert!(tool_frames >= 2);
    let Some(ItemDetail::Tool { output, .. }) = events.iter().rev().find_map(|e| match e {
        Event::ItemCompleted { detail, .. } if !matches!(detail, ItemDetail::Text) => Some(detail),
        _ => None,
    }) else {
        panic!("the MCP call completes");
    };
    assert_eq!(output.as_deref(), Some("Forecast for Oslo: sunny, 21 C"));

    // The permission names it too, so a policy rule for the server's tools matches.
    let detail = events
        .iter()
        .find_map(|e| match e {
            Event::PermissionRequested { detail, .. } => detail.clone(),
            _ => None,
        })
        .unwrap();
    assert!(is_forecast(&detail), "{detail:#?}");
    let request = Request::new(None, Some(&detail));
    let allow = |tool: &str| Policy {
        rules: vec![Rule {
            decision: Decision::Allow,
            tool: Some(tool.into()),
            path: None,
            command: None,
            read_only: false,
        }],
    };
    for tool in ["mcp__weather__get_forecast", "mcp__weather__*", "mcp"] {
        assert_eq!(
            allow(tool).decide(&request, "/home/v/proj"),
            Some((Decision::Allow, 0)),
            "{tool}"
        );
    }
    for tool in ["shell", "mcp__other__*"] {
        assert_eq!(allow(tool).decide(&request, "/home/v/proj"), None, "{tool}");
    }
    assert_eq!(
        states(&events),
        [
            RunState::Idle,
            RunState::Working { progress: None },
            RunState::Blocked {
                kind: BlockKind::Permission
            },
            RunState::Working { progress: None },
            RunState::Done,
        ]
    );
}

/// Copilot CLI 1.0.127 in its default (manual) permission mode, recorded
/// 2026-12-21: `ls` asks with `_meta["github.com/copilot"].readOnly: true`
/// on the `session/request_permission`, `echo hi > b.txt` asks without it.
/// (With `clientCapabilities._meta["github.com/copilot"]
/// .approveReadOnlyShellCommands: true` on `initialize` Copilot runs `ls`
/// without asking; ACC doesn't send it, so its policy and clients decide.)
const COPILOT_READONLY_OUT: &str = include_str!("fixtures/acp/copilot-1.0.127-readonly.out.ndjson");
const COPILOT_READONLY_IN: &str = include_str!("fixtures/acp/copilot-1.0.127-readonly.in.ndjson");

#[test]
fn copilot_marks_read_only_shell_commands() {
    use acc_core::policy::{Decision, Policy, Request, Rule};

    let prompt = "Run the shell command 'ls' in the current directory, then the shell command 'echo hi > b.txt'. Run each as its own separate shell command, and nothing else.";
    let mut d = AcpDriver::new(Harness::Copilot, AcpConfig::new("/home/v/proj", Start::New));
    let mut written = d.handshake();
    let mut events = Vec::new();
    for line in COPILOT_READONLY_OUT.split_inclusive('\n') {
        for ev in d.on_output(line.as_bytes()) {
            written.extend(d.poll_transmit());
            match &ev {
                Event::SessionStarted { .. } => {
                    written.extend(d.command(Command::prompt(prompt)).unwrap());
                }
                Event::PermissionRequested {
                    request_id, options, ..
                } => written.extend(
                    d.command(Command::AnswerPermission {
                        request_id: request_id.clone(),
                        option_id: options[0].id.clone(),
                    })
                    .unwrap(),
                ),
                _ => {}
            }
            events.push(ev);
        }
        written.extend(d.poll_transmit());
    }
    assert_eq!(
        json_lines(std::str::from_utf8(&written).unwrap()),
        json_lines(COPILOT_READONLY_IN),
        "ACC wrote what the recording client did"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Unrecognized { .. })),
        "{events:#?}"
    );
    assert_eq!(events.last(), Some(&Event::TurnCompleted));

    let requests: Vec<(String, Request)> = events
        .iter()
        .filter_map(|e| match e {
            Event::PermissionRequested {
                title,
                detail,
                read_only,
                ..
            } => {
                let mut r = Request::new(None, detail.as_ref());
                r.read_only = *read_only;
                Some((title.clone(), r))
            }
            _ => None,
        })
        .collect();
    let flags: Vec<(&str, bool)> = requests.iter().map(|(t, r)| (t.as_str(), r.read_only)).collect();
    assert_eq!(flags, [("ls", true), ("echo hi > b.txt", false)]);

    let read_only_shell = Policy {
        rules: vec![Rule {
            decision: Decision::Allow,
            tool: Some("shell".into()),
            path: None,
            command: None,
            read_only: true,
        }],
    };
    let decisions: Vec<_> = requests
        .iter()
        .map(|(_, r)| read_only_shell.decide(r, "/home/v/proj"))
        .collect();
    assert_eq!(decisions, [Some((Decision::Allow, 0)), None]);
}

/// opencode 2.6.7 against a real model: a prompt starts a background
/// subagent and ends; the child asks for a permission; a second prompt runs
/// and ends, a third is cancelled, and only then is the child's request
/// answered, which it was still waiting for: its report wakes the agent.
/// Recorded with a raw ACP client that wrote what ACC writes. Paths
/// normalized, model and command lists cut down.
const OPENCODE_CHILD_ASKS_OUT: &str =
    include_str!("fixtures/acp/opencode-2.6.7-background-permission.out.ndjson");
const OPENCODE_CHILD_ASKS_IN: &str =
    include_str!("fixtures/acp/opencode-2.6.7-background-permission.in.ndjson");

#[test]
fn opencode_background_permission_outlives_later_prompts_and_a_cancel() {
    use acc_core::acp::WOKEN_TURN_QUIET_MS;

    let prompts: Vec<String> = json_lines(OPENCODE_CHILD_ASKS_IN)
        .iter()
        .filter(|m| m["method"] == "session/prompt")
        .map(|m| m["params"]["prompt"][0]["text"].as_str().unwrap().to_owned())
        .collect();
    let blocked = RunState::Blocked {
        kind: BlockKind::Permission,
    };
    let mut d = AcpDriver::new(Harness::Opencode, AcpConfig::new("/home/v/proj", Start::New));
    let mut written = d.handshake();
    let mut events = Vec::new();
    let mut state = None;
    let mut turns = 0;
    let mut asked = None;
    let mut cancelled = false;
    for line in OPENCODE_CHILD_ASKS_OUT.split_inclusive('\n') {
        let got = d.on_output(line.as_bytes());
        written.extend(d.poll_transmit());
        for ev in got {
            match &ev {
                Event::SessionStarted { .. } => {
                    written.extend(d.command(Command::prompt(&prompts[0])).unwrap());
                }
                Event::StateChanged(s) => state = Some(s.state.clone()),
                Event::PermissionRequested {
                    request_id, item_id, ..
                } => {
                    assert_eq!(turns, 1, "the child asks after the turn that started it");
                    asked = Some((request_id.clone(), item_id.clone().unwrap()));
                    written.extend(d.command(Command::prompt(&prompts[1])).unwrap());
                }
                Event::PermissionResolved { .. } => panic!("the child still waits: {ev:?}"),
                Event::TurnCompleted => {
                    turns += 1;
                    match turns {
                        1 => assert_eq!(state, Some(RunState::Waiting)),
                        2 => written.extend(d.command(Command::prompt(&prompts[2])).unwrap()),
                        3 => {
                            assert_eq!(state.as_ref(), Some(&blocked), "blocked after the cancel");
                            d.take_events();
                            written.extend(
                                d.command(Command::AnswerPermission {
                                    request_id: asked.clone().unwrap().0,
                                    option_id: "once".into(),
                                })
                                .expect("the request is still open"),
                            );
                            // Nothing more comes until the child is done.
                            assert_eq!(states(&d.take_events()), [RunState::Waiting]);
                        }
                        n => panic!("turn {n}"),
                    }
                }
                _ => {}
            }
            events.push(ev);
        }
        if asked.is_some() && turns < 3 {
            assert_eq!(state.as_ref(), Some(&blocked), "{line}");
        }
        if turns == 2 && !cancelled && line.contains("agent_thought_chunk") {
            cancelled = true;
            written.extend(d.command(Command::Interrupt).unwrap());
        }
    }
    assert_eq!(turns, 3);
    assert_eq!(
        json_lines(&String::from_utf8(written).unwrap()),
        json_lines(OPENCODE_CHILD_ASKS_IN),
        "ACC wrote what the recording client did"
    );
    assert!(!events.iter().any(|e| matches!(e, Event::Unrecognized { .. })));

    // The tool call it asked about shows under the subagent. opencode never
    // reports it finished, which doesn't keep the woken turn from ending.
    let tool = asked.unwrap().1;
    let subagent = events
        .iter()
        .find_map(|e| match e {
            Event::ItemStarted {
                id,
                kind: ItemKind::Subagent,
                ..
            } => Some(id.clone()),
            _ => None,
        })
        .unwrap();
    assert!(events.iter().any(|e| matches!(e,
        Event::ItemStarted { id, parent, .. } if *id == tool && parent.as_ref() == Some(&subagent))));
    assert_eq!(d.quiet_after_ms(), Some(WOKEN_TURN_QUIET_MS));
    let quiet = d.on_quiet();
    assert_eq!(states(&quiet), [RunState::Done]);
    assert_eq!(quiet.last(), Some(&Event::TurnCompleted));
}

/// Mistral Vibe 3.2.7 (`vibe-acp`, recorded 2026-12-30): `initialize`,
/// `session/new` (mode/model/thinking `configOptions`), `availableCommands`,
/// reasoning, `bash` tool call (`_meta.tool_name: "bash"`), agent message,
/// and per-turn usage.
const VIBE_OUT: &str = include_str!("fixtures/acp/vibe-3.2.7.out.ndjson");
const VIBE_IN: &str = include_str!("fixtures/acp/vibe-3.2.7.in.ndjson");

#[test]
fn vibe_recorded_turn_options_and_bash_tool() {
    use acc_core::item::ItemDetail;

    let mut d = AcpDriver::new(Harness::Vibe, AcpConfig::new("/home/v/proj", Start::New));
    let mut written = d.handshake();
    let mut events = Vec::new();
    for line in VIBE_OUT.split_inclusive('\n') {
        for piece in line.as_bytes().chunks(97) {
            for ev in d.on_output(piece) {
                if let Event::SessionStarted { .. } = &ev {
                    written.extend(d.poll_transmit());
                    written.extend(
                        d.command(Command::prompt(
                            "Use your shell/bash tool to run `echo ACC_TOOL_OK` and report its output.",
                        ))
                        .unwrap(),
                    );
                }
                events.push(ev);
            }
            written.extend(d.poll_transmit());
        }
    }
    assert_eq!(
        json_lines(std::str::from_utf8(&written).unwrap()),
        json_lines(VIBE_IN),
        "ACC must write exactly what vibe-acp accepted"
    );
    assert!(
        !events.iter().any(|e| matches!(e, Event::Unrecognized { .. })),
        "{events:#?}"
    );
    let model = d
        .options()
        .iter()
        .find(|o| o.id == OptionId::Model)
        .expect("model option");
    assert_eq!(model.current.as_deref(), Some("mistral-5-0-flash"));
    let mode = d
        .options()
        .iter()
        .find(|o| o.id == OptionId::Mode)
        .expect("mode option");
    assert_eq!(mode.current.as_deref(), Some("accept-edits"));
    assert!(mode.values.contains(&"auto-approve".to_owned()));
    let effort = d
        .options()
        .iter()
        .find(|o| o.id == OptionId::Effort)
        .expect("thinking/effort option");
    assert_eq!(effort.current.as_deref(), Some("high"));

    let cmd_item = events.iter().rev().find_map(|e| match e {
        Event::ItemCompleted {
            detail:
                ItemDetail::Command {
                    tool,
                    command,
                    output,
                    ..
                },
            ..
        } => Some((tool.as_str(), command.as_str(), output.as_str())),
        _ => None,
    });
    assert_eq!(cmd_item, Some(("bash", "echo ACC_TOOL_OK", "ACC_TOOL_OK\n")));
    assert_eq!(
        states(&events),
        [
            RunState::Idle,
            RunState::Working { progress: None },
            RunState::Done,
        ]
    );
}
