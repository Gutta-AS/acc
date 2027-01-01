//! End-to-end sans-IO tests for `acc_flow::FlowEngine`.

use std::collections::BTreeMap;

use acc_core::Harness;
use acc_flow::presets::{RaceCompetitor, plan_decompose_swarm, race as race_node};
use acc_flow::{
    Action, ConflictPolicy, FlowEngine, FlowStatus, MergeStrategy, Node, NodeStatus, TaskOutcome, TaskResult,
    VerifyReport, Workflow, WorktreeRef,
};
use serde_json::json;

fn completed_agent(
    text: impl Into<String>,
    session_id: Option<&str>,
    worktree: Option<WorktreeRef>,
) -> TaskOutcome {
    TaskOutcome::AgentCompleted {
        text: text.into(),
        session_id: session_id.map(str::to_owned),
        resolved_model: None,
        turns: 1,
        worktree,
        diff: None,
        verify: None,
        usage: None,
    }
}

#[test]
fn plan_decompose_swarm_full_lifecycle() {
    let wf = plan_decompose_swarm();
    wf.validate().expect("preset workflow validates");

    // Verify YAML and JSON round-trip cleanly.
    let yaml = wf.to_yaml().expect("serialize yaml");
    let from_yaml = Workflow::from_str_auto(&yaml).expect("parse yaml");
    assert_eq!(wf, from_yaml);

    let mut inputs = BTreeMap::new();
    inputs.insert("task".to_owned(), json!("Add OAuth2 PKCE support"));
    let mut engine = FlowEngine::new("run-1", wf, inputs).expect("create engine");

    // Step 1: Claude plans.
    let actions = engine.poll();
    assert_eq!(actions.len(), 1);
    let Action::RunAgent(plan_task) = &actions[0] else {
        panic!("expected plan agent task");
    };
    assert_eq!(plan_task.step_id, "plan");
    assert_eq!(plan_task.harness, Harness::Claude);
    assert!(plan_task.prompt.contains("Add OAuth2 PKCE support"));
    assert!(plan_task.isolated_worktree.is_none());

    engine
        .complete(TaskResult {
            task_id: plan_task.task_id.clone(),
            outcome: completed_agent(
                "1. Add PKCE verifier\n2. Update token endpoint\n3. Add integration tests",
                Some("s-plan"),
                None,
            ),
        })
        .expect("complete plan");

    // Step 2: Antigravity/Gemini decomposes plan into JSON subtasks.
    let actions = engine.poll();
    assert_eq!(actions.len(), 1);
    let Action::RunAgent(decomp_task) = &actions[0] else {
        panic!("expected decompose agent task");
    };
    assert_eq!(decomp_task.step_id, "decompose");
    assert_eq!(decomp_task.harness, Harness::Antigravity);
    assert!(decomp_task.prompt.contains("Add PKCE verifier"));

    // Simulate Gemini wrapping JSON in markdown fences.
    engine
        .complete(TaskResult {
            task_id: decomp_task.task_id.clone(),
            outcome: completed_agent(
                "Here are the subtasks:\n```json\n{\n  \"subtasks\": [\n    {\"id\": \"pkce\", \"title\": \"PKCE helper\", \"files\": [\"src/pkce.rs\"], \"prompt\": \"Implement S256 verifier\"},\n    {\"id\": \"token\", \"title\": \"Token exchange\", \"files\": [\"src/token.rs\"], \"prompt\": \"Send code_verifier\"},\n    {\"id\": \"tests\", \"title\": \"Tests\", \"files\": [\"tests/pkce.rs\"], \"prompt\": \"Add PKCE tests\"}\n  ]\n}\n```",
                Some("s-decomp"),
                None,
            ),
        })
        .expect("complete decompose");

    // Step 3: Gate pauses for approval.
    let actions = engine.poll();
    assert_eq!(actions.len(), 1);
    assert_eq!(engine.status(), FlowStatus::WaitingForGate);
    let Action::AwaitGate(gate) = &actions[0] else {
        panic!("expected gate");
    };
    assert!(gate.prompt.contains("PKCE helper"));

    // Snapshot & restore right in the middle of the workflow!
    let snap_json = serde_json::to_string(&engine.snapshot()).expect("serialize snapshot");
    let restored_snap = serde_json::from_str(&snap_json).expect("deserialize snapshot");
    let mut engine = FlowEngine::restore(restored_snap).expect("restore engine");
    assert_eq!(engine.status(), FlowStatus::WaitingForGate);

    engine
        .complete(TaskResult {
            task_id: gate.task_id.clone(),
            outcome: TaskOutcome::GateResolved {
                approved: true,
                feedback: None,
            },
        })
        .expect("approve gate");

    // Step 4: Dynamic swarm expands into 3 isolated DeepSeek workers (max_concurrency=4 -> all 3 launch).
    let actions = engine.poll();
    assert_eq!(actions.len(), 3);
    for (idx, act) in actions.iter().enumerate() {
        let Action::RunAgent(w) = act else {
            panic!("expected worker agent");
        };
        assert_eq!(w.harness, Harness::Opencode);
        assert_eq!(w.model.as_deref(), Some("deepseek/deepseek-chat"));
        let wt_plan = w
            .isolated_worktree
            .as_ref()
            .expect("worker must have isolated worktree");
        assert!(acc_core::worktree::valid_name(&wt_plan.name));
        assert!(w.prompt.contains(&format!("Subtask #{idx}")));

        engine
            .complete(TaskResult {
                task_id: w.task_id.clone(),
                outcome: completed_agent(
                    format!("Implemented subtask {idx}"),
                    Some(&format!("s-w-{idx}")),
                    Some(WorktreeRef {
                        name: wt_plan.name.clone(),
                        branch: format!("acc/{}", wt_plan.name),
                        cwd: Some(format!("/tmp/wt/{}", wt_plan.name)),
                    }),
                ),
            })
            .expect("complete worker");
    }

    // Step 5: Swarm emits MergeWorktrees for all 3 worker branches.
    let actions = engine.poll();
    assert_eq!(actions.len(), 1);
    let Action::MergeWorktrees(merge) = &actions[0] else {
        panic!("expected merge task");
    };
    assert_eq!(merge.worktrees.len(), 3);
    assert_eq!(merge.strategy, MergeStrategy::Squash);

    engine
        .complete(TaskResult {
            task_id: merge.task_id.clone(),
            outcome: TaskOutcome::MergeCompleted {
                merged: merge.worktrees.iter().map(|w| w.branch.clone()).collect(),
                skipped: Vec::new(),
                error: None,
            },
        })
        .expect("complete merge");

    // Step 6: Final Claude review receives aggregated swarm summaries.
    let actions = engine.poll();
    assert_eq!(actions.len(), 1);
    let Action::RunAgent(review) = &actions[0] else {
        panic!("expected review agent");
    };
    assert_eq!(review.step_id, "review");
    assert!(review.prompt.contains("Implemented subtask 0"));
    assert!(review.prompt.contains("Implemented subtask 2"));

    engine
        .complete(TaskResult {
            task_id: review.task_id.clone(),
            outcome: completed_agent("LGTM — all 3 subtasks integrated cleanly.", Some("s-rev"), None),
        })
        .expect("complete review");

    assert!(engine.poll().is_empty());
    assert!(engine.is_finished());
    assert_eq!(engine.status(), FlowStatus::Completed);
    assert_eq!(
        engine.output().map(|o| o.text.as_str()),
        Some("LGTM — all 3 subtasks integrated cleanly.")
    );
}

#[test]
fn retry_feeds_error_and_reuses_isolated_worktree() {
    let wf = Workflow::builder("retry-test").root(
        Node::agent("coder", Harness::Codex)
            .isolated_worktree()
            .prompt("Fix bug")
            .expect_json()
            .max_retries(1)
            .build(),
    );

    let mut engine = FlowEngine::new("run-retry", wf, BTreeMap::new()).expect("engine");

    // Attempt 1: returns invalid JSON -> triggers automatic retry.
    let actions = engine.poll();
    assert_eq!(actions.len(), 1);
    let Action::RunAgent(a1) = &actions[0] else {
        panic!("expected agent");
    };
    let wt1 = a1.isolated_worktree.clone().expect("isolated wt");
    assert_eq!(a1.attempt, 1);

    engine
        .complete(TaskResult {
            task_id: a1.task_id.clone(),
            outcome: completed_agent(
                "not json at all",
                None,
                Some(WorktreeRef {
                    name: wt1.name.clone(),
                    branch: format!("acc/{}", wt1.name),
                    cwd: Some("/tmp/wt1".to_owned()),
                }),
            ),
        })
        .expect("complete attempt 1");

    // Attempt 2: reuses the exact same worktree and includes failure context in prompt.
    let actions = engine.poll();
    assert_eq!(actions.len(), 1);
    let Action::RunAgent(a2) = &actions[0] else {
        panic!("expected retry agent");
    };
    assert_eq!(a2.attempt, 2);
    assert_eq!(a2.isolated_worktree.as_ref(), Some(&wt1));
    assert!(a2.prompt.contains("expected JSON output"));

    engine
        .complete(TaskResult {
            task_id: a2.task_id.clone(),
            outcome: completed_agent(r#"{"ok": true}"#, None, None),
        })
        .expect("complete attempt 2");

    assert!(engine.poll().is_empty());
    assert_eq!(engine.status(), FlowStatus::Completed);
    assert_eq!(
        engine.output().and_then(|o| o.json.as_ref()),
        Some(&json!({"ok": true}))
    );
}

#[test]
fn map_respects_concurrency_and_composes_nested_sequence() {
    // Each swarm item runs a 2-step sequence: `impl` (isolated worktree) -> `check` (inherits worktree).
    let item_pipeline = Node::sequence(
        "item_flow",
        vec![
            Node::agent("impl", Harness::Opencode)
                .isolated_worktree()
                .prompt("Do {{item}}")
                .build(),
            Node::shell("check", "echo verified {{item}}").build(),
        ],
    );

    let wf = Workflow::builder("nested-swarm")
        .required_input("tasks", "List of task strings")
        .root(
            Node::map("swarm", "inputs.tasks", item_pipeline)
                .max_concurrency(2)
                .merge(MergeStrategy::Merge)
                .on_conflict(ConflictPolicy::Skip)
                .build(),
        );

    let mut inputs = BTreeMap::new();
    inputs.insert("tasks".to_owned(), json!(["a", "b", "c"]));
    let mut engine = FlowEngine::new("run-nested", wf, inputs).expect("engine");

    // Concurrency = 2: only items 0 and 1 start.
    let wave1 = engine.poll();
    assert_eq!(wave1.len(), 2);
    let Action::RunAgent(w0) = &wave1[0] else {
        panic!("expected w0");
    };
    let Action::RunAgent(w1) = &wave1[1] else {
        panic!("expected w1");
    };
    let wt0 = w0.isolated_worktree.clone().expect("wt0");
    let wt1 = w1.isolated_worktree.clone().expect("wt1");

    // Complete w0's `impl` -> w0's `check` runs in inherited wt0! Item 2 still waits because 2 sequences are active.
    engine
        .complete(TaskResult {
            task_id: w0.task_id.clone(),
            outcome: completed_agent(
                "done a",
                None,
                Some(WorktreeRef {
                    name: wt0.name.clone(),
                    branch: format!("acc/{}", wt0.name),
                    cwd: Some("/tmp/wt0".to_owned()),
                }),
            ),
        })
        .expect("complete w0");

    let wave2 = engine.poll();
    assert_eq!(wave2.len(), 1);
    let Action::RunShell(s0) = &wave2[0] else {
        panic!("expected shell check for item 0");
    };
    assert_eq!(
        s0.worktree.as_ref().map(|w| w.name.as_str()),
        Some(wt0.name.as_str())
    );

    // Finish item 0's shell -> frees a slot, so item 2 starts immediately!
    engine
        .complete(TaskResult {
            task_id: s0.task_id.clone(),
            outcome: TaskOutcome::ShellCompleted {
                stdout: "verified a\n".to_owned(),
                stderr: String::new(),
                exit_code: 0,
            },
        })
        .expect("complete s0");

    let wave3 = engine.poll();
    assert_eq!(wave3.len(), 1);
    let Action::RunAgent(w2) = &wave3[0] else {
        panic!("expected item 2 agent");
    };
    assert_eq!(w2.prompt, "Do c");
    let wt2 = w2.isolated_worktree.clone().expect("wt2");

    // Finish w1 and w2 through impl -> check.
    for (w, wt_name, tag) in [(w1, wt1.name, "b"), (w2, wt2.name, "c")] {
        engine
            .complete(TaskResult {
                task_id: w.task_id.clone(),
                outcome: completed_agent(
                    format!("done {tag}"),
                    None,
                    Some(WorktreeRef {
                        name: wt_name.clone(),
                        branch: format!("acc/{wt_name}"),
                        cwd: Some(format!("/tmp/{wt_name}")),
                    }),
                ),
            })
            .expect("complete agent");
    }
    let checks = engine.poll();
    assert_eq!(checks.len(), 2);
    for act in checks {
        let Action::RunShell(sh) = act else {
            panic!("expected shell check");
        };
        engine
            .complete(TaskResult {
                task_id: sh.task_id,
                outcome: TaskOutcome::ShellCompleted {
                    stdout: "ok\n".to_owned(),
                    stderr: String::new(),
                    exit_code: 0,
                },
            })
            .expect("complete check");
    }

    // All 3 nested sequences inherited their worktree to their final step, so Map emits MergeWorktrees!
    let merges = engine.poll();
    assert_eq!(merges.len(), 1);
    let Action::MergeWorktrees(m) = &merges[0] else {
        panic!("expected merge");
    };
    assert_eq!(m.worktrees.len(), 3);
    engine
        .complete(TaskResult {
            task_id: m.task_id.clone(),
            outcome: TaskOutcome::MergeCompleted {
                merged: vec![m.worktrees[0].branch.clone(), m.worktrees[2].branch.clone()],
                skipped: vec![m.worktrees[1].branch.clone()],
                error: Some("conflict on b".to_owned()),
            },
        })
        .expect("complete merge");

    // ConflictPolicy::Skip allows completion!
    assert!(engine.poll().is_empty());
    assert_eq!(engine.status(), FlowStatus::Completed);
    assert!(engine.traces().iter().all(|t| t.status == NodeStatus::Completed));
}

#[test]
fn race_node_composes_inside_plan_race_judge_pipeline() {
    let competitors = vec![
        RaceCompetitor {
            id: "codex-a".into(),
            harness: Harness::Codex,
            model: Some("gpt-5".into()),
            permission: None,
            agent: None,
            account: None,
            launcher: None,
            worktree_name: Some("wt-codex-a".into()),
            artifact_dir: None,
            verify_env: BTreeMap::new(),
            labels: BTreeMap::new(),
        },
        RaceCompetitor {
            id: "deepseek-b".into(),
            harness: Harness::Opencode,
            model: Some("deepseek/deepseek-chat".into()),
            permission: None,
            agent: None,
            account: None,
            launcher: None,
            worktree_name: Some("wt-deepseek-b".into()),
            artifact_dir: None,
            verify_env: BTreeMap::new(),
            labels: BTreeMap::new(),
        },
    ];

    let wf = Workflow::builder("plan-race-judge").root(Node::sequence(
        "main",
        vec![
            Node::agent("plan", Harness::Claude).prompt("Draft plan").build(),
            race_node(
                "bakeoff",
                competitors,
                "Implement this plan:\n{{steps.plan.text}}",
                None,
                Vec::new(),
                false,
                true,
                None,
                false,
                Some("cargo test".into()),
                2,
            ),
            Node::agent("judge", Harness::Claude)
                .prompt("Pick the winning solution:\n{{steps.bakeoff.text}}")
                .build(),
        ],
    ));

    let mut engine = FlowEngine::new("run-race-flow", wf, BTreeMap::new()).expect("engine");

    // 1. Plan runs first.
    let a = engine.poll();
    assert_eq!(a.len(), 1);
    let Action::RunAgent(plan) = &a[0] else {
        panic!("expected plan");
    };
    engine
        .complete(TaskResult {
            task_id: plan.task_id.clone(),
            outcome: completed_agent("Use trait Foo", None, None),
        })
        .expect("complete plan");

    // 2. Embedded race fans out both competitors with rendered upstream plan & explicit worktree names.
    let race_actions = engine.poll();
    assert_eq!(race_actions.len(), 2);
    for act in &race_actions {
        let Action::RunAgent(t) = act else {
            panic!("expected race competitor");
        };
        assert!(t.prompt.contains("Use trait Foo"));
        assert!(!t.verify_fatal);
        let wt = t.isolated_worktree.as_ref().expect("isolated wt");
        engine
            .complete(TaskResult {
                task_id: t.task_id.clone(),
                outcome: TaskOutcome::AgentCompleted {
                    text: format!("Solution by {}", t.step_id),
                    session_id: None,
                    resolved_model: t.model.clone(),
                    turns: 1,
                    worktree: Some(WorktreeRef {
                        name: wt.name.clone(),
                        branch: format!("acc/{}", wt.name),
                        cwd: None,
                    }),
                    diff: None,
                    verify: Some(VerifyReport {
                        command: "cargo test".into(),
                        passed: t.step_id == "codex-a",
                        exit_code: Some(if t.step_id == "codex-a" { 0 } else { 1 }),
                        ..VerifyReport::default()
                    }),
                    usage: None,
                },
            })
            .expect("complete competitor");
    }

    // 3. Judge receives both solutions from the embedded race.
    let judge_actions = engine.poll();
    assert_eq!(judge_actions.len(), 1);
    let Action::RunAgent(judge) = &judge_actions[0] else {
        panic!("expected judge");
    };
    assert!(judge.prompt.contains("Solution by codex-a"));
    assert!(judge.prompt.contains("Solution by deepseek-b"));

    engine
        .complete(TaskResult {
            task_id: judge.task_id.clone(),
            outcome: completed_agent("Winner: codex-a", None, None),
        })
        .expect("complete judge");

    assert!(engine.poll().is_empty());
    assert_eq!(engine.status(), FlowStatus::Completed);
}

#[test]
fn yaml_accepts_agy_alias_and_validates_errors() {
    let yaml = r#"
name: agy-alias
root:
  kind: agent
  id: planner
  harness: agy
  model: gemini-neon
  prompt: "Hello {{inputs.name}}"
"#;
    let wf = Workflow::from_str_auto(yaml).expect("parse yaml with agy alias");
    wf.validate().expect("valid");
    let Node::Agent(spec) = &wf.root else {
        panic!("expected agent");
    };
    assert_eq!(spec.harness, Harness::Antigravity);

    // Duplicate IDs must fail validation.
    let dup = Workflow::builder("dup").root(Node::sequence(
        "seq",
        vec![
            Node::shell("same", "echo 1").build(),
            Node::shell("same", "echo 2").build(),
        ],
    ));
    assert!(dup.validate().is_err());
}
