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
    let engine = FlowEngine::new("local-test-1", wf, inputs).expect("create engine");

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
    assert!(out_dir.join("flow-run.json").exists());
    assert!(
        events
            .iter()
            .any(|e| matches!(e, RunnerEvent::FlowFinished { .. }))
    );

    let fanout_trace = report
        .traces
        .iter()
        .find(|t| t.logical_id == "fanout")
        .expect("fanout trace");
    let fanout_text = &fanout_trace.output.as_ref().expect("fanout output").text;
    assert!(fanout_text.contains("hi-alpha-0"));
    assert!(fanout_text.contains("hi-beta-1"));
    assert!(fanout_text.contains("hi-gamma-2"));

    let _ = std::fs::remove_dir_all(&out_dir);
}
