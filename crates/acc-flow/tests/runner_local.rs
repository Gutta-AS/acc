//! Local integration tests for `acc_flow::runner::FlowRunner` over `Host::local()`.

#![cfg(all(feature = "runner", unix))]

use std::collections::BTreeMap;
use std::sync::Arc;

use acc_flow::runner::{FlowRunner, GateDecision, RunnerConfig, RunnerEvent};
use acc_flow::{FlowEngine, FlowStatus, Node, Workflow};
use acc_ssh::Host;
use serde_json::json;

#[tokio::test]
async fn runs_sequence_map_gate_retry_shell_locally() {
    let wf = Workflow::builder("local-shell-swarm")
        .required_input("prefix", "Greeting prefix")
        .root(Node::sequence(
            "main",
            vec![
                Node::shell("produce", r#"printf '["alpha","beta","gamma"]'"#)
                    .expect_json()
                    .build(),
                Node::gate("confirm", "Items: {{steps.produce.json}}"),
                Node::retry(
                    "flaky_retry",
                    1,
                    Node::shell(
                        "flaky",
                        r#"if [ "{{retry.attempt}}" = "1" ]; then echo "boom" >&2; exit 1; else printf "recovered"; fi"#,
                    )
                    .build(),
                ),
                Node::map(
                    "fanout",
                    "steps.produce.json",
                    Node::shell("echo_item", "printf '{{inputs.prefix}}-{{item}}-{{item_index}}'").build(),
                )
                .max_concurrency(2)
                .build(),
                Node::shell("summary", "printf '{{steps.flaky_retry.text}}'").build(),
            ],
        ));

    let mut inputs = BTreeMap::new();
    inputs.insert("prefix".to_owned(), json!("hi"));
    let mut trace_ctx = BTreeMap::new();
    trace_ctx.insert("traceparent".to_owned(), "00-deadbeef-cafebabe-01".to_owned());
    let engine = FlowEngine::new("local-test-1", wf, inputs)
        .expect("create engine")
        .with_trace_context(trace_ctx.clone());

    let host = Arc::new(Host::local());
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();
    let out_dir = std::env::temp_dir().join(format!("acc-flow-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&out_dir);

    let mut cfg = RunnerConfig::new(cwd);
    cfg.out_dir = Some(out_dir.clone());
    cfg.auto_approve_gates = false;

    let mut events = Vec::new();
    let mut gate_seen = false;
    let report = FlowRunner::run(
        engine,
        host,
        cfg,
        |ev| events.push(ev),
        |gate| {
            gate_seen = true;
            assert!(gate.prompt.contains("alpha"));
            GateDecision {
                approved: true,
                feedback: Some("go".to_owned()),
            }
        },
    )
    .await
    .expect("run flow");

    assert!(gate_seen);
    assert_eq!(report.status, FlowStatus::Completed);
    assert_eq!(report.output.as_ref().map(|o| o.text.as_str()), Some("recovered"));
    assert_eq!(report.trace_context, trace_ctx);
    assert!(report.started_at_ms > 0);
    assert!(report.finished_at_ms >= report.started_at_ms);
    assert!(out_dir.join("flow-run.json").exists());
    assert!(matches!(
        events.first(),
        Some(RunnerEvent::FlowStarted { trace_context, .. }) if trace_context == &trace_ctx
    ));
    assert!(matches!(events.last(), Some(RunnerEvent::FlowFinished { .. })));
    for pair in events.windows(2) {
        assert!(pair[0].at_ms() <= pair[1].at_ms());
    }

    let fanout_trace = report
        .traces
        .iter()
        .find(|t| t.logical_id == "fanout")
        .expect("fanout trace");
    assert_eq!(fanout_trace.parent_instance_id.as_deref(), Some("main"));
    assert!(fanout_trace.started_at_ms.is_some());
    assert!(fanout_trace.finished_at_ms >= fanout_trace.started_at_ms);
    let fanout_text = &fanout_trace.output.as_ref().expect("fanout output").text;
    assert!(fanout_text.contains("hi-alpha-0"));
    assert!(fanout_text.contains("hi-beta-1"));
    assert!(fanout_text.contains("hi-gamma-2"));

    let _ = std::fs::remove_dir_all(&out_dir);
}

#[tokio::test]
async fn emits_mid_step_session_updates_for_agent_steps() {
    use acc_core::harness::Launcher;
    use acc_core::{Event, Harness};
    use std::os::unix::fs::PermissionsExt;

    let script_path = std::env::temp_dir().join(format!("acc-flow-fake-claude-{}.sh", std::process::id()));
    let script = r#"#!/bin/sh
printf '%s\n' '{"type":"system","subtype":"init","session_id":"fake-sess-1","model":"claude-test"}'
IFS= read -r _line || true
printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}}'
printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"hello "}}}'
printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"telemetry"}}}'
printf '%s\n' '{"type":"assistant","message":{"id":"m1","role":"assistant","content":[{"type":"text","text":"hello telemetry"}]}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"hello telemetry","total_cost_usd":0.001,"usage":{"input_tokens":10,"output_tokens":5}}'
"#;
    std::fs::write(&script_path, script).expect("write fake claude");
    let mut perms = std::fs::metadata(&script_path).expect("meta").permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&script_path, perms).expect("chmod");

    let launcher = Launcher {
        prefix: Vec::new(),
        program: Some(script_path.to_string_lossy().into_owned()),
        args: Vec::new(),
    };

    let wf = Workflow::builder("agent-telemetry").root(
        Node::agent("speak", Harness::Claude)
            .prompt("say hi")
            .launcher(launcher)
            .build(),
    );

    let host = Arc::new(Host::local());
    let cwd = std::env::temp_dir().to_string_lossy().into_owned();

    // Default config: emit_step_events = true, emit_step_deltas = false
    let engine = FlowEngine::new("agent-tel-1", wf.clone(), BTreeMap::new()).expect("engine");
    let mut cfg = RunnerConfig::new(cwd.clone());
    cfg.write_report = false;
    let mut events = Vec::new();
    let report = FlowRunner::run(
        engine,
        host.clone(),
        cfg,
        |ev| events.push(ev),
        |_| GateDecision {
            approved: true,
            feedback: None,
        },
    )
    .await
    .expect("run fake agent");
    assert_eq!(report.status, FlowStatus::Completed);
    let step_events: Vec<&Event> = events
        .iter()
        .filter_map(|e| match e {
            RunnerEvent::StepSessionUpdate { session_event, .. } => Some(session_event.as_ref()),
            _ => None,
        })
        .collect();
    assert!(
        !step_events.is_empty(),
        "expected live StepSessionUpdate hooks during agent execution"
    );
    assert!(
        !step_events.iter().any(|e| matches!(e, Event::ItemDelta { .. })),
        "ItemDelta should be suppressed when emit_step_deltas is false"
    );

    // With emit_step_deltas = true, deltas also stream through.
    let engine2 = FlowEngine::new("agent-tel-2", wf, BTreeMap::new()).expect("engine2");
    let mut cfg2 = RunnerConfig::new(cwd);
    cfg2.write_report = false;
    cfg2.emit_step_deltas = true;
    let mut events2 = Vec::new();
    let report2 = FlowRunner::run(
        engine2,
        host,
        cfg2,
        |ev| events2.push(ev),
        |_| GateDecision {
            approved: true,
            feedback: None,
        },
    )
    .await
    .expect("run fake agent with deltas");
    assert_eq!(report2.status, FlowStatus::Completed);
    assert!(events2.iter().any(|e| matches!(
        e,
        RunnerEvent::StepSessionUpdate { session_event, .. } if matches!(session_event.as_ref(), Event::ItemDelta { .. })
    )));

    let _ = std::fs::remove_file(&script_path);
}
