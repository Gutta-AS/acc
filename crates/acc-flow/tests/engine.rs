//! End-to-end sans-IO tests for `acc_flow::FlowEngine` and its composable LEGO bricks.

use std::collections::BTreeMap;

use acc_core::Harness;
use acc_flow::presets::{RaceCompetitor, plan_decompose_swarm, race as race_node};
use acc_flow::{
    Action, ConflictPolicy, DiffStats, FlowEngine, FlowStatus, MergeStrategy, Node, NodeStatus, TaskOutcome,
    TaskResult, Workflow, WorktreeRef,
};
use serde_json::json;

fn completed_agent(text: impl Into<String>, session_id: Option<&str>) -> TaskOutcome {
    TaskOutcome::AgentCompleted {
        text: text.into(),
        session_id: session_id.map(str::to_owned),
        resolved_model: None,
        turns: 1,
        duration_ms: 10,
        usage: None,
    }
}

fn completed_shell(stdout: impl Into<String>, stderr: impl Into<String>, exit_code: i32) -> TaskOutcome {
    TaskOutcome::ShellCompleted {
        stdout: stdout.into(),
        stderr: stderr.into(),
        exit_code: Some(exit_code),
        timed_out: false,
        duration_ms: 5,
        stdout_path: None,
        stderr_path: None,
    }
}

#[test]
fn plan_decompose_swarm_full_lifecycle() {
    let wf = plan_decompose_swarm();
    wf.validate().expect("preset workflow validates");

    // Verify JSON (and YAML when enabled) round-trip cleanly (including Worktree and Retry bricks).
    let json_str = wf.to_json_pretty().expect("serialize json");
    let from_json = Workflow::from_json(&json_str).expect("parse json");
    assert_eq!(wf, from_json);
    #[cfg(feature = "yaml")]
    {
        let yaml = wf.to_yaml().expect("serialize yaml");
        let from_yaml = Workflow::from_str_auto(&yaml).expect("parse yaml");
        assert_eq!(wf, from_yaml);
    }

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
    assert!(plan_task.worktree.is_none());

    engine
        .complete(TaskResult {
            task_id: plan_task.task_id.clone(),
            outcome: completed_agent(
                "1. Add PKCE verifier\n2. Update token endpoint\n3. Add integration tests",
                Some("s-plan"),
            ),
        })
        .expect("complete plan");

    // Step 2: Antigravity/Gemini (wrapped in Retry) decomposes plan into JSON subtasks.
    let actions = engine.poll();
    assert_eq!(actions.len(), 1);
    let Action::RunAgent(decomp_task) = &actions[0] else {
        panic!("expected decompose agent task");
    };
    assert_eq!(decomp_task.step_id, "decompose");
    assert_eq!(decomp_task.harness, Harness::Antigravity);
    assert!(decomp_task.prompt.contains("Add PKCE verifier"));

    engine
        .complete(TaskResult {
            task_id: decomp_task.task_id.clone(),
            outcome: completed_agent(
                "Here are the subtasks:\n```json\n{\n  \"subtasks\": [\n    {\"id\": \"pkce\", \"title\": \"PKCE helper\", \"files\": [\"src/pkce.rs\"], \"prompt\": \"Implement S256 verifier\"},\n    {\"id\": \"token\", \"title\": \"Token exchange\", \"files\": [\"src/token.rs\"], \"prompt\": \"Send code_verifier\"},\n    {\"id\": \"tests\", \"title\": \"Tests\", \"files\": [\"tests/pkce.rs\"], \"prompt\": \"Add PKCE tests\"}\n  ]\n}\n```",
                Some("s-decomp"),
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

    // Step 4a: Swarm expands into 3 Worktree bricks -> 3 PrepareWorktree actions.
    let wt_actions = engine.poll();
    assert_eq!(wt_actions.len(), 3);
    for act in &wt_actions {
        let Action::PrepareWorktree(wt) = act else {
            panic!("expected PrepareWorktree");
        };
        assert!(acc_core::worktree::valid_name(&wt.name));
        engine
            .complete(TaskResult {
                task_id: wt.task_id.clone(),
                outcome: TaskOutcome::WorktreePrepared {
                    worktree: WorktreeRef {
                        name: wt.name.clone(),
                        branch: format!("acc/{}", wt.name),
                        cwd: Some(format!("/tmp/wt/{}", wt.name)),
                    },
                },
            })
            .expect("complete worktree prepare");
    }

    // Step 4b: 3 DeepSeek workers run inside their prepared worktrees.
    let agent_actions = engine.poll();
    assert_eq!(agent_actions.len(), 3);
    for (idx, act) in agent_actions.iter().enumerate() {
        let Action::RunAgent(w) = act else {
            panic!("expected worker agent");
        };
        assert_eq!(w.harness, Harness::Opencode);
        assert_eq!(w.model.as_deref(), Some("deepseek/deepseek-chat"));
        assert!(w.worktree.is_some());
        assert!(w.prompt.contains(&format!("Subtask #{idx}")));

        engine
            .complete(TaskResult {
                task_id: w.task_id.clone(),
                outcome: completed_agent(format!("Implemented subtask {idx}"), Some(&format!("s-w-{idx}"))),
            })
            .expect("complete worker");
    }

    // Step 4c: Each worker runs its verify shell brick in the same worktree.
    let verify_actions = engine.poll();
    assert_eq!(verify_actions.len(), 3);
    for act in &verify_actions {
        let Action::RunShell(sh) = act else {
            panic!("expected verify shell");
        };
        assert_eq!(sh.step_id, "verify");
        assert!(sh.worktree.is_some());
        engine
            .complete(TaskResult {
                task_id: sh.task_id.clone(),
                outcome: completed_shell("ok\n", "", 0),
            })
            .expect("complete verify");
    }

    // Step 4d: Each Worktree brick captures its unified diff.
    let diff_actions = engine.poll();
    assert_eq!(diff_actions.len(), 3);
    for act in &diff_actions {
        let Action::CaptureDiff(d) = act else {
            panic!("expected CaptureDiff");
        };
        engine
            .complete(TaskResult {
                task_id: d.task_id.clone(),
                outcome: TaskOutcome::DiffCaptured {
                    diff: Some(DiffStats {
                        files: 1,
                        added: 12,
                        removed: 2,
                        path: None,
                    }),
                },
            })
            .expect("complete diff");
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
    assert!(review.prompt.contains("ok"));

    engine
        .complete(TaskResult {
            task_id: review.task_id.clone(),
            outcome: completed_agent("LGTM — all 3 subtasks integrated cleanly.", Some("s-rev")),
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
fn retry_wraps_sequence_and_reuses_enclosing_worktree() {
    // Pure LEGO composition: Worktree(Retry(Sequence([Agent, Shell])))
    let wf = Workflow::builder("retry-test").root(
        Node::worktree(
            "iso",
            Node::retry(
                "retry_loop",
                1,
                Node::sequence(
                    "code_and_test",
                    vec![
                        Node::agent("coder", Harness::Codex).prompt("Fix bug").build(),
                        Node::shell("tests", "cargo test").build(),
                    ],
                ),
            ),
        )
        .name("wt-fix")
        .build(),
    );

    let mut engine = FlowEngine::new("run-retry", wf, BTreeMap::new()).expect("engine");

    // 1. Worktree prepares once.
    let a = engine.poll();
    assert_eq!(a.len(), 1);
    let Action::PrepareWorktree(wt) = &a[0] else {
        panic!("expected PrepareWorktree");
    };
    assert_eq!(wt.name, "wt-fix");
    let wt_ref = WorktreeRef {
        name: "wt-fix".into(),
        branch: "acc/wt-fix".into(),
        cwd: Some("/tmp/wt-fix".into()),
    };
    engine
        .complete(TaskResult {
            task_id: wt.task_id.clone(),
            outcome: TaskOutcome::WorktreePrepared {
                worktree: wt_ref.clone(),
            },
        })
        .expect("prepare");

    // 2. Attempt 1: Agent runs inside wt-fix, succeeds; Shell fails!
    let a = engine.poll();
    let Action::RunAgent(a1) = &a[0] else {
        panic!("expected agent attempt 1");
    };
    assert_eq!(a1.worktree.as_ref(), Some(&wt_ref));
    engine
        .complete(TaskResult {
            task_id: a1.task_id.clone(),
            outcome: completed_agent("attempted fix", None),
        })
        .expect("agent 1");

    let a = engine.poll();
    let Action::RunShell(s1) = &a[0] else {
        panic!("expected shell attempt 1");
    };
    assert_eq!(s1.worktree.as_ref(), Some(&wt_ref));
    engine
        .complete(TaskResult {
            task_id: s1.task_id.clone(),
            outcome: completed_shell("", "assertion failed in test_foo", 1),
        })
        .expect("shell 1");

    // 3. Attempt 2: Retry re-runs Sequence in the EXACT SAME worktree, feeding shell error into Agent!
    let a = engine.poll();
    assert_eq!(a.len(), 1);
    let Action::RunAgent(a2) = &a[0] else {
        panic!("expected agent attempt 2");
    };
    assert_eq!(a2.worktree.as_ref(), Some(&wt_ref));
    assert!(a2.prompt.contains("assertion failed in test_foo"));
    engine
        .complete(TaskResult {
            task_id: a2.task_id.clone(),
            outcome: completed_agent("fixed test_foo", None),
        })
        .expect("agent 2");

    let a = engine.poll();
    let Action::RunShell(s2) = &a[0] else {
        panic!("expected shell attempt 2");
    };
    assert_eq!(s2.worktree.as_ref(), Some(&wt_ref));
    engine
        .complete(TaskResult {
            task_id: s2.task_id.clone(),
            outcome: completed_shell("test result: ok", "", 0),
        })
        .expect("shell 2");

    // 4. Worktree captures diff once after Retry succeeds.
    let a = engine.poll();
    assert_eq!(a.len(), 1);
    let Action::CaptureDiff(d) = &a[0] else {
        panic!("expected CaptureDiff");
    };
    assert_eq!(d.worktree, wt_ref);
    engine
        .complete(TaskResult {
            task_id: d.task_id.clone(),
            outcome: TaskOutcome::DiffCaptured {
                diff: Some(DiffStats {
                    files: 1,
                    added: 4,
                    removed: 1,
                    path: None,
                }),
            },
        })
        .expect("diff");

    assert!(engine.poll().is_empty());
    assert_eq!(engine.status(), FlowStatus::Completed);
    let out = engine.output().expect("output");
    assert_eq!(out.worktree.as_ref(), Some(&wt_ref));
    assert_eq!(out.diff.as_ref().map(|d| d.added), Some(4));
}

#[test]
fn map_respects_concurrency_and_composes_worktree_around_sequence() {
    // Each swarm item is Worktree(Sequence([Agent, Shell])).
    let item_pipeline = Node::worktree(
        "item_wt",
        Node::sequence(
            "item_flow",
            vec![
                Node::agent("impl", Harness::Opencode)
                    .prompt("Do {{item}}")
                    .build(),
                Node::shell("check", "echo verified {{item}}").build(),
            ],
        ),
    )
    .build();

    let wf = Workflow::builder("nested-swarm")
        .required_input("tasks", "List of task strings")
        .root(
            Node::merge(
                "integrate",
                Node::sequence(
                    "swarm_then_gate",
                    vec![
                        Node::map("swarm", "inputs.tasks", item_pipeline)
                            .max_concurrency(2)
                            .build(),
                        Node::gate("review_before_merge", "Ready to merge {{steps.swarm.text}}?"),
                    ],
                ),
            )
            .strategy(MergeStrategy::Merge)
            .on_conflict(ConflictPolicy::Skip)
            .build(),
        );

    let mut inputs = BTreeMap::new();
    inputs.insert("tasks".to_owned(), json!(["a", "b", "c"]));
    let mut engine = FlowEngine::new("run-nested", wf, inputs).expect("engine");

    // Concurrency = 2: only items 0 and 1 start (preparing worktrees).
    let wave1 = engine.poll();
    assert_eq!(wave1.len(), 2);
    let Action::PrepareWorktree(wt0) = &wave1[0] else {
        panic!("expected wt0");
    };
    let Action::PrepareWorktree(wt1) = &wave1[1] else {
        panic!("expected wt1");
    };

    for (wt, tag) in [(wt0, "0"), (wt1, "1")] {
        engine
            .complete(TaskResult {
                task_id: wt.task_id.clone(),
                outcome: TaskOutcome::WorktreePrepared {
                    worktree: WorktreeRef {
                        name: wt.name.clone(),
                        branch: format!("acc/{}", wt.name),
                        cwd: Some(format!("/tmp/wt{tag}")),
                    },
                },
            })
            .expect("prepare");
    }

    // Both agents launch inside their worktrees.
    let agents = engine.poll();
    assert_eq!(agents.len(), 2);
    let Action::RunAgent(w0) = &agents[0] else {
        panic!("expected w0");
    };
    let Action::RunAgent(w1) = &agents[1] else {
        panic!("expected w1");
    };
    let w0_wt = w0.worktree.clone().expect("w0 wt");

    // Complete w0 -> w0's shell runs in same worktree; item 2 still waits because 2 items are active.
    engine
        .complete(TaskResult {
            task_id: w0.task_id.clone(),
            outcome: completed_agent("done a", None),
        })
        .expect("complete w0");

    let s0_acts = engine.poll();
    assert_eq!(s0_acts.len(), 1);
    let Action::RunShell(s0) = &s0_acts[0] else {
        panic!("expected s0");
    };
    assert_eq!(s0.worktree.as_ref(), Some(&w0_wt));
    engine
        .complete(TaskResult {
            task_id: s0.task_id.clone(),
            outcome: completed_shell("verified a\n", "", 0),
        })
        .expect("complete s0");

    // w0 captures diff -> frees a slot -> item 2 starts!
    let d0_acts = engine.poll();
    assert_eq!(d0_acts.len(), 1);
    let Action::CaptureDiff(d0) = &d0_acts[0] else {
        panic!("expected d0");
    };
    engine
        .complete(TaskResult {
            task_id: d0.task_id.clone(),
            outcome: TaskOutcome::DiffCaptured { diff: None },
        })
        .expect("diff d0");

    // Item 2 prepares its worktree now!
    let wave3 = engine.poll();
    assert_eq!(wave3.len(), 1);
    let Action::PrepareWorktree(wt2) = &wave3[0] else {
        panic!("expected wt2");
    };
    engine
        .complete(TaskResult {
            task_id: wt2.task_id.clone(),
            outcome: TaskOutcome::WorktreePrepared {
                worktree: WorktreeRef {
                    name: wt2.name.clone(),
                    branch: format!("acc/{}", wt2.name),
                    cwd: Some("/tmp/wt2".into()),
                },
            },
        })
        .expect("prepare wt2");

    // Finish w1 and item 2.
    engine
        .complete(TaskResult {
            task_id: w1.task_id.clone(),
            outcome: completed_agent("done b", None),
        })
        .expect("w1");
    let next = engine.poll();
    assert_eq!(next.len(), 2); // s1 + w2
    for act in next {
        match act {
            Action::RunShell(sh) => engine
                .complete(TaskResult {
                    task_id: sh.task_id,
                    outcome: completed_shell("ok\n", "", 0),
                })
                .expect("s1"),
            Action::RunAgent(ag) => {
                assert_eq!(ag.prompt, "Do c");
                engine
                    .complete(TaskResult {
                        task_id: ag.task_id,
                        outcome: completed_agent("done c", None),
                    })
                    .expect("w2");
            }
            other => panic!("unexpected action {other:?}"),
        }
    }

    // Drain remaining shell + diffs, then approve gate before merge!
    let mut saw_gate = false;
    loop {
        let acts = engine.poll();
        if acts.is_empty() {
            break;
        }
        let mut saw_merge = false;
        for act in acts {
            match act {
                Action::RunShell(sh) => engine
                    .complete(TaskResult {
                        task_id: sh.task_id,
                        outcome: completed_shell("ok\n", "", 0),
                    })
                    .expect("shell"),
                Action::CaptureDiff(d) => engine
                    .complete(TaskResult {
                        task_id: d.task_id,
                        outcome: TaskOutcome::DiffCaptured { diff: None },
                    })
                    .expect("diff"),
                Action::AwaitGate(g) => {
                    saw_gate = true;
                    assert_eq!(g.step_id, "review_before_merge");
                    engine
                        .complete(TaskResult {
                            task_id: g.task_id,
                            outcome: TaskOutcome::GateResolved {
                                approved: true,
                                feedback: None,
                            },
                        })
                        .expect("gate");
                }
                Action::MergeWorktrees(m) => {
                    assert!(saw_gate, "gate must approve before MergeWorktrees runs");
                    saw_merge = true;
                    assert_eq!(m.worktrees.len(), 3);
                    engine
                        .complete(TaskResult {
                            task_id: m.task_id,
                            outcome: TaskOutcome::MergeCompleted {
                                merged: vec![m.worktrees[0].branch.clone(), m.worktrees[2].branch.clone()],
                                skipped: vec![m.worktrees[1].branch.clone()],
                                error: Some("conflict on b".to_owned()),
                            },
                        })
                        .expect("merge");
                }
                other => panic!("unexpected {other:?}"),
            }
        }
        if saw_merge {
            break;
        }
    }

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
                Some(("cargo test".into(), 120)),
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
    let Action::RunAgent(plan) = &a[0] else {
        panic!("expected plan");
    };
    engine
        .complete(TaskResult {
            task_id: plan.task_id.clone(),
            outcome: completed_agent("Use trait Foo", None),
        })
        .expect("complete plan");

    // 2a. Race prepares both worktrees concurrently.
    let wts = engine.poll();
    assert_eq!(wts.len(), 2);
    for act in wts {
        let Action::PrepareWorktree(wt) = act else {
            panic!("expected PrepareWorktree");
        };
        engine
            .complete(TaskResult {
                task_id: wt.task_id,
                outcome: TaskOutcome::WorktreePrepared {
                    worktree: WorktreeRef {
                        name: wt.name.clone(),
                        branch: format!("acc/{}", wt.name),
                        cwd: Some(format!("/tmp/{}", wt.name)),
                    },
                },
            })
            .expect("prepare wt");
    }

    // 2b. Both race competitors run with rendered upstream plan.
    let race_agents = engine.poll();
    assert_eq!(race_agents.len(), 2);
    for act in race_agents {
        let Action::RunAgent(t) = act else {
            panic!("expected race competitor");
        };
        assert!(t.prompt.contains("Use trait Foo"));
        assert!(t.worktree.is_some());
        engine
            .complete(TaskResult {
                task_id: t.task_id,
                outcome: completed_agent(format!("Solution by {}", t.step_id), None),
            })
            .expect("complete competitor");
    }

    // 2c. Both verify shells run (allow_failure=true: one passes, one fails, both still complete!).
    let verifies = engine.poll();
    assert_eq!(verifies.len(), 2);
    for act in verifies {
        let Action::RunShell(sh) = act else {
            panic!("expected verify shell");
        };
        assert!(sh.allow_failure);
        let code = if sh.step_id.starts_with("codex-a") { 0 } else { 1 };
        engine
            .complete(TaskResult {
                task_id: sh.task_id,
                outcome: completed_shell(format!("verify {code}"), "", code),
            })
            .expect("complete verify");
    }

    // 2d. Both worktrees capture diffs.
    let diffs = engine.poll();
    assert_eq!(diffs.len(), 2);
    for act in diffs {
        let Action::CaptureDiff(d) = act else {
            panic!("expected CaptureDiff");
        };
        engine
            .complete(TaskResult {
                task_id: d.task_id,
                outcome: TaskOutcome::DiffCaptured { diff: None },
            })
            .expect("capture diff");
    }

    // 3. Judge runs after embedded race finishes.
    let judge_actions = engine.poll();
    assert_eq!(judge_actions.len(), 1);
    let Action::RunAgent(judge) = &judge_actions[0] else {
        panic!("expected judge");
    };
    assert_eq!(judge.step_id, "judge");
    engine
        .complete(TaskResult {
            task_id: judge.task_id.clone(),
            outcome: completed_agent("Winner: codex-a", None),
        })
        .expect("complete judge");

    assert!(engine.poll().is_empty());
    assert_eq!(engine.status(), FlowStatus::Completed);
}

#[cfg(feature = "yaml")]
#[test]
fn yaml_accepts_agy_alias_and_validates_errors() {
    let yaml = r#"
name: agy-alias
root:
  kind: retry
  id: outer_retry
  max_retries: 2
  body:
    kind: worktree
    id: iso
    body:
      kind: agent
      id: planner
      harness: agy
      model: gemini-neon
      prompt: "Hello {{inputs.name}}"
"#;
    let wf = Workflow::from_str_auto(yaml).expect("parse yaml with retry + worktree + agy alias");
    wf.validate().expect("valid");
    let Node::Retry(r) = &wf.root else {
        panic!("expected retry");
    };
    let Node::Worktree(wt) = r.body.as_ref() else {
        panic!("expected worktree");
    };
    let Node::Agent(spec) = wt.body.as_ref() else {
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

#[test]
fn poll_at_complete_at_stamps_timing_parent_links_and_trace_context() {
    let wf = Workflow::builder("telemetry-hooks").root(Node::sequence(
        "root",
        vec![
            Node::agent("plan", Harness::Claude)
                .prompt("Make a plan")
                .label("env", "step-override")
                .build(),
            Node::shell("check", "echo ok").build(),
        ],
    ));

    let mut trace_ctx = BTreeMap::new();
    trace_ctx.insert(
        "traceparent".to_owned(),
        "00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01".to_owned(),
    );
    trace_ctx.insert("env".to_owned(), "workflow-default".to_owned());

    let mut engine = FlowEngine::new("trace-run-1", wf, BTreeMap::new())
        .expect("create engine")
        .with_trace_context(trace_ctx.clone());

    let actions = engine.poll_at(1_000);
    assert_eq!(actions.len(), 1);
    let Action::RunAgent(task) = &actions[0] else {
        panic!("expected RunAgent");
    };
    assert_eq!(
        task.labels.get("traceparent").map(String::as_str),
        Some("00-4bf92f3577b34da6a3ce929d0e0e4736-00f067aa0ba902b7-01")
    );
    // Explicit step label overrides workflow trace_context on collision.
    assert_eq!(task.labels.get("env").map(String::as_str), Some("step-override"));
    assert_eq!(
        task.labels.get("acc.flow.run").map(String::as_str),
        Some("trace-run-1")
    );
    assert_eq!(
        task.labels.get("acc.flow.step").map(String::as_str),
        Some("root/plan")
    );
    assert_eq!(
        task.labels.get("acc.flow.task").map(String::as_str),
        Some(task.task_id.as_str())
    );

    // Snapshot/restore preserves trace_context and started_at_ms.
    let snap = engine.snapshot();
    assert_eq!(snap.trace_context, trace_ctx);
    let mut engine = FlowEngine::restore(snap).expect("restore");
    assert_eq!(engine.trace_context(), &trace_ctx);

    engine
        .complete_at(
            TaskResult {
                task_id: task.task_id.clone(),
                outcome: completed_agent("plan done", None),
            },
            1_450,
        )
        .expect("complete plan");

    let actions2 = engine.poll_at(1_500);
    assert_eq!(actions2.len(), 1);
    let Action::RunShell(sh) = &actions2[0] else {
        panic!("expected RunShell");
    };
    engine
        .complete_at(
            TaskResult {
                task_id: sh.task_id.clone(),
                outcome: completed_shell("ok", "", 0),
            },
            1_620,
        )
        .expect("complete check");
    assert!(engine.poll_at(1_620).is_empty());

    let traces = engine.traces();
    let root = traces.iter().find(|t| t.instance_id == "root").expect("root");
    assert_eq!(root.parent_instance_id, None);
    assert_eq!(root.started_at_ms, Some(1_000));
    assert_eq!(root.finished_at_ms, Some(1_620));
    assert_eq!(root.duration_ms(), Some(620));

    let plan = traces
        .iter()
        .find(|t| t.instance_id == "root/plan")
        .expect("plan");
    assert_eq!(plan.parent_instance_id.as_deref(), Some("root"));
    assert_eq!(plan.started_at_ms, Some(1_000));
    assert_eq!(plan.finished_at_ms, Some(1_450));
    assert_eq!(plan.duration_ms(), Some(450));

    let check = traces
        .iter()
        .find(|t| t.instance_id == "root/check")
        .expect("check");
    assert_eq!(check.parent_instance_id.as_deref(), Some("root"));
    assert_eq!(check.started_at_ms, Some(1_500));
    assert_eq!(check.finished_at_ms, Some(1_620));
    assert_eq!(check.duration_ms(), Some(120));
}
