//! Live `acc-flow` execution manager pushing real-time traces & gate checkpoints
//! into [`acc_sync::host_sync::SyncEngine`].

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use acc_flow::runner::{FlowRunner, GateDecision, RunnerConfig, RunnerEvent};
use acc_flow::{FlowEngine, FlowStatus, Node, NodeTrace, Workflow};
use acc_sync::host_sync::SyncEngine;
use acc_sync::ingest::{ingest_flow_gate_open, ingest_flow_gate_resolve};
use acc_sync::{FlowRecord, Patch, PendingGate};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, oneshot};

static FLOW_SEQ: AtomicU64 = AtomicU64::new(1);

/// Preset metadata exposed to the web UI.
#[derive(Debug, Clone, Serialize)]
pub struct FlowPresetInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub requires_api_key: bool,
    pub yaml: String,
    pub default_inputs: BTreeMap<String, Value>,
}

/// Request payload for `POST /api/flows/run`.
#[derive(Debug, Clone, Deserialize)]
pub struct StartFlowRequest {
    #[serde(default = "default_host")]
    pub host_id: String,
    pub cwd: Option<String>,
    /// Preset id (`demo-shell-swarm`, `plan-decompose-swarm`, `parallel-review`)
    /// OR raw YAML/JSON workflow spec in `yaml`.
    pub preset: Option<String>,
    pub yaml: Option<String>,
    #[serde(default)]
    pub inputs: BTreeMap<String, Value>,
    #[serde(default)]
    pub auto_approve_gates: bool,
    #[serde(default)]
    pub timeout_secs: Option<u64>,
}

fn default_host() -> String {
    "local".to_owned()
}

/// Response for `POST /api/flows/run`.
#[derive(Debug, Clone, Serialize)]
pub struct StartFlowResponse {
    pub run_id: String,
    pub workflow_name: String,
}

type GateWaiterMap = Arc<Mutex<BTreeMap<(String, String), oneshot::Sender<GateDecision>>>>;

/// Manages active flow runs and interactive gate waiters.
#[derive(Debug, Default, Clone)]
pub struct FlowManager {
    waiters: GateWaiterMap,
}

impl FlowManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the built-in presets including an instant zero-API-key shell demo
    /// exercising `Sequence`, `Gate`, `Retry`, `Map`, and `Shell`.
    pub fn presets() -> Vec<FlowPresetInfo> {
        let demo = demo_shell_swarm();
        let swarm = acc_flow::presets::plan_decompose_swarm();
        let review = acc_flow::presets::parallel_review_synthesize();

        vec![
            FlowPresetInfo {
                id: "demo-shell-swarm".into(),
                name: "Instant Demo Shell Swarm".into(),
                description: "Zero-API-key local demo: produces JSON items, pauses at a live Gate in the Attention Inbox, retries a failing step, and fans out 3 concurrent Map workers.".into(),
                requires_api_key: false,
                yaml: demo.to_yaml().unwrap_or_default(),
                default_inputs: BTreeMap::from([("label".into(), json!("acc-demo"))]),
            },
            FlowPresetInfo {
                id: "plan-decompose-swarm".into(),
                name: "Plan -> Decompose -> Swarm -> Merge -> Review".into(),
                description: "Claude plans -> Antigravity/Gemini decomposes JSON subtasks -> Human Gate -> DeepSeek Map(Worktree(Retry(Agent + Verify))) -> Squash Merge -> Claude review.".into(),
                requires_api_key: true,
                yaml: swarm.to_yaml().unwrap_or_default(),
                default_inputs: BTreeMap::from([
                    ("task".into(), json!("Add unit tests for edge cases")),
                    ("verify".into(), json!("true")),
                ]),
            },
            FlowPresetInfo {
                id: "parallel-review".into(),
                name: "Parallel Multi-Model Review".into(),
                description: "Fans out independent code review across Claude, Codex, and Antigravity concurrently, then synthesizes one prioritized action list.".into(),
                requires_api_key: true,
                yaml: review.to_yaml().unwrap_or_default(),
                default_inputs: BTreeMap::from([("focus".into(), json!("HEAD~1..HEAD"))]),
            },
        ]
    }

    /// Resolves a waiting gate when the frontend dispatches `Mutation::ResolveGate`.
    pub async fn resolve_gate(
        &self,
        run_id: &str,
        task_id: &str,
        approved: bool,
        feedback: Option<String>,
    ) -> bool {
        let tx = self
            .waiters
            .lock()
            .await
            .remove(&(run_id.to_owned(), task_id.to_owned()));
        if let Some(sender) = tx {
            let _ = sender.send(GateDecision { approved, feedback });
            true
        } else {
            false
        }
    }

    /// Starts a workflow run asynchronously and streams every status/trace/gate
    /// update into `sync`.
    pub async fn start(
        &self,
        sync: SyncEngine,
        default_cwd: &str,
        req: StartFlowRequest,
    ) -> Result<StartFlowResponse, String> {
        let host = sync
            .host(&req.host_id)
            .await
            .ok_or_else(|| format!("unknown host {:?}", req.host_id))?;

        let workflow = if let Some(raw) = req.yaml.as_deref().filter(|s| !s.trim().is_empty()) {
            Workflow::from_str_auto(raw).map_err(|e| format!("parse workflow: {e}"))?
        } else {
            match req.preset.as_deref().unwrap_or("demo-shell-swarm") {
                "demo-shell-swarm" => demo_shell_swarm(),
                "plan-decompose-swarm" => acc_flow::presets::plan_decompose_swarm(),
                "parallel-review" => acc_flow::presets::parallel_review_synthesize(),
                other => return Err(format!("unknown preset {other:?}")),
            }
        };

        let seq = FLOW_SEQ.fetch_add(1, Ordering::Relaxed);
        let run_id = format!("flow-{}-{seq}", now_ms() % 1_000_000);
        let workflow_name = workflow.name.clone();
        let cwd = req.cwd.unwrap_or_else(|| default_cwd.to_owned());

        let engine = FlowEngine::new(&run_id, workflow, req.inputs).map_err(|e| e.to_string())?;
        let initial_traces = engine.traces();

        // Publish initial Running record immediately into SyncStore.
        sync.commit(vec![Patch::FlowUpsert(Box::new(FlowRecord {
            run_id: run_id.clone(),
            host_id: req.host_id.clone(),
            workflow_name: workflow_name.clone(),
            cwd: cwd.clone(),
            status: FlowStatus::Running,
            error: None,
            total_cost_usd: 0.0,
            total_input_tokens: 0,
            total_output_tokens: 0,
            traces: initial_traces,
            pending_gates: Vec::new(),
            updated_at_ms: now_ms(),
        }))])
        .await;

        let run_id_ret = run_id.clone();
        let waiters = self.waiters.clone();
        let host_id = req.host_id.clone();
        let run_id_bg = run_id.clone();
        let workflow_name_bg = workflow_name.clone();
        let cwd_bg = cwd.clone();
        let auto_approve = req.auto_approve_gates;
        let timeout_secs = req.timeout_secs.unwrap_or(600);

        tokio::spawn(async move {
            enum FlowCommit {
                Progress {
                    status: FlowStatus,
                    error: Option<String>,
                    traces: Vec<NodeTrace>,
                },
                GateOpen(acc_flow::GateTask),
                GateResolve(String),
            }

            let mut cfg = RunnerConfig::new(&cwd_bg);
            cfg.write_report = false;
            cfg.default_timeout_secs = timeout_secs;
            cfg.auto_approve_gates = auto_approve;

            let (commit_tx, mut commit_rx) = tokio::sync::mpsc::unbounded_channel::<FlowCommit>();
            let sync_fwd = sync.clone();
            let run_id_fwd = run_id_bg.clone();
            let host_id_fwd = host_id.clone();
            let wf_fwd = workflow_name_bg.clone();
            let cwd_fwd = cwd_bg.clone();

            let forwarder = tokio::spawn(async move {
                while let Some(ev) = commit_rx.recv().await {
                    match ev {
                        FlowCommit::Progress {
                            status,
                            error,
                            traces,
                        } => {
                            let existing_gates = sync_fwd
                                .store()
                                .read()
                                .await
                                .state()
                                .flows
                                .get(&run_id_fwd)
                                .map(|f| f.pending_gates.clone())
                                .unwrap_or_default();
                            let effective_status = if existing_gates.is_empty() {
                                status
                            } else {
                                FlowStatus::WaitingForGate
                            };
                            let _ = sync_fwd
                                .commit(vec![Patch::FlowUpsert(Box::new(FlowRecord {
                                    run_id: run_id_fwd.clone(),
                                    host_id: host_id_fwd.clone(),
                                    workflow_name: wf_fwd.clone(),
                                    cwd: cwd_fwd.clone(),
                                    status: effective_status,
                                    error,
                                    total_cost_usd: 0.0,
                                    total_input_tokens: 0,
                                    total_output_tokens: 0,
                                    traces,
                                    pending_gates: existing_gates,
                                    updated_at_ms: now_ms(),
                                }))])
                                .await;
                        }
                        FlowCommit::GateOpen(gate_c) => {
                            let mut patches = vec![ingest_flow_gate_open(&run_id_fwd, &gate_c, now_ms())];
                            if let Some(mut flow) = sync_fwd
                                .store()
                                .read()
                                .await
                                .state()
                                .flows
                                .get(&run_id_fwd)
                                .cloned()
                            {
                                flow.status = FlowStatus::WaitingForGate;
                                if !flow.pending_gates.iter().any(|g| g.task_id == gate_c.task_id) {
                                    flow.pending_gates.push(PendingGate::from_task(&gate_c, now_ms()));
                                }
                                flow.updated_at_ms = now_ms();
                                patches = vec![Patch::FlowUpsert(Box::new(flow))];
                            }
                            let _ = sync_fwd.commit(patches).await;
                        }
                        FlowCommit::GateResolve(task_id) => {
                            let _ = sync_fwd
                                .commit(vec![ingest_flow_gate_resolve(&run_id_fwd, &task_id)])
                                .await;
                        }
                    }
                }
            });

            let live_traces: Arc<std::sync::Mutex<Vec<NodeTrace>>> =
                Arc::new(std::sync::Mutex::new(Vec::new()));
            let traces_ev = live_traces.clone();
            let ev_tx = commit_tx.clone();
            let gate_tx = commit_tx;

            let report_res = FlowRunner::run(
                engine,
                host,
                cfg,
                move |ev| {
                    let traces_c = traces_ev.clone();

                    let status_and_err = match &ev {
                        RunnerEvent::FlowStarted { .. } | RunnerEvent::StepSessionUpdate { .. } => return,
                        RunnerEvent::ActionDispatched {
                            instance_id,
                            step_id,
                            kind,
                            at_ms,
                            ..
                        } => {
                            if let Ok(mut list) = traces_c.lock() {
                                if let Some(t) = list.iter_mut().find(|t| t.instance_id == *instance_id) {
                                    t.status = acc_flow::NodeStatus::Running;
                                    t.attempts += 1;
                                    t.finished_at_ms = None;
                                } else {
                                    list.push(NodeTrace {
                                        instance_id: instance_id.clone(),
                                        parent_instance_id: instance_id
                                            .rsplit_once('/')
                                            .map(|(p, _)| p.to_owned()),
                                        logical_id: step_id.clone(),
                                        kind: kind.clone(),
                                        status: acc_flow::NodeStatus::Running,
                                        failure_kind: None,
                                        attempts: 1,
                                        started_at_ms: Some(*at_ms),
                                        finished_at_ms: None,
                                        output: None,
                                    });
                                }
                            }
                            (FlowStatus::Running, None)
                        }
                        RunnerEvent::TaskFinished {
                            instance_id,
                            step_id,
                            ok,
                            failure_kind,
                            error,
                            at_ms,
                            ..
                        } => {
                            if let Ok(mut list) = traces_c.lock() {
                                let new_status = if *ok {
                                    acc_flow::NodeStatus::Completed
                                } else {
                                    acc_flow::NodeStatus::Failed {
                                        error: error.clone().unwrap_or_else(|| "step failed".to_owned()),
                                    }
                                };
                                if let Some(t) = list.iter_mut().find(|t| t.instance_id == *instance_id) {
                                    t.status = new_status;
                                    t.failure_kind = *failure_kind;
                                    t.finished_at_ms = Some(*at_ms);
                                } else {
                                    list.push(NodeTrace {
                                        instance_id: instance_id.clone(),
                                        parent_instance_id: instance_id
                                            .rsplit_once('/')
                                            .map(|(p, _)| p.to_owned()),
                                        logical_id: step_id.clone(),
                                        kind: "step".into(),
                                        status: new_status,
                                        failure_kind: *failure_kind,
                                        attempts: 1,
                                        started_at_ms: None,
                                        finished_at_ms: Some(*at_ms),
                                        output: None,
                                    });
                                }
                            }
                            (FlowStatus::Running, None)
                        }
                        RunnerEvent::MergeWorktree { .. } => (FlowStatus::Running, None),
                        // Final authoritative traces (with full NodeOutput & usage) are
                        // committed after the ordered forwarder drains below.
                        RunnerEvent::FlowFinished { .. } => return,
                    };

                    let traces_snapshot = traces_c.lock().map(|g| g.clone()).unwrap_or_default();
                    let (status, error) = status_and_err;
                    let _ = ev_tx.send(FlowCommit::Progress {
                        status,
                        error,
                        traces: traces_snapshot,
                    });
                },
                move |gate| {
                    let (tx, rx) = oneshot::channel();
                    let key = (run_id_bg.clone(), gate.task_id.clone());
                    let waiters_c = waiters.clone();
                    let gate_tx_c = gate_tx.clone();
                    let gate_c = gate.clone();

                    tokio::task::block_in_place(|| {
                        tokio::runtime::Handle::current().block_on(async move {
                            waiters_c.lock().await.insert(key, tx);
                        });
                        let _ = gate_tx_c.send(FlowCommit::GateOpen(gate_c));
                        let decision = rx.blocking_recv().unwrap_or(GateDecision {
                            approved: false,
                            feedback: Some("gate channel closed".into()),
                        });
                        let _ = gate_tx_c.send(FlowCommit::GateResolve(gate.task_id.clone()));
                        decision
                    })
                },
            )
            .await;

            // Both closure senders (`ev_tx`, `gate_tx`) were dropped when `FlowRunner::run`
            // completed, so `forwarder` finishes once all intermediate commits are applied.
            let _ = forwarder.await;

            match report_res {
                Ok(report) => {
                    let _ = sync
                        .commit(vec![Patch::FlowUpsert(Box::new(FlowRecord {
                            run_id: report.run_id,
                            host_id,
                            workflow_name: report.workflow_name,
                            cwd: report.cwd,
                            status: report.status,
                            error: report.error,
                            total_cost_usd: report.total_cost_usd,
                            total_input_tokens: report.total_input_tokens,
                            total_output_tokens: report.total_output_tokens,
                            traces: report.traces,
                            pending_gates: Vec::new(),
                            updated_at_ms: now_ms(),
                        }))])
                        .await;
                }
                Err(e) => {
                    let _ = sync
                        .commit(vec![Patch::FlowUpsert(Box::new(FlowRecord {
                            run_id,
                            host_id,
                            workflow_name: workflow_name_bg,
                            cwd: cwd_bg,
                            status: FlowStatus::Failed,
                            error: Some(e.to_string()),
                            total_cost_usd: 0.0,
                            total_input_tokens: 0,
                            total_output_tokens: 0,
                            traces: live_traces.lock().map(|g| g.clone()).unwrap_or_default(),
                            pending_gates: Vec::new(),
                            updated_at_ms: now_ms(),
                        }))])
                        .await;
                }
            }
        });

        Ok(StartFlowResponse {
            run_id: run_id_ret,
            workflow_name,
        })
    }
}

/// Instant zero-API-key workflow exercising `Sequence`, `Shell -> JSON`, `Gate`,
/// `Retry`, and bounded-concurrency `Map`.
pub fn demo_shell_swarm() -> Workflow {
    Workflow::builder("demo-shell-swarm")
        .description("Zero-API-key showcase: JSON produce -> Gate -> Retry -> 3-way Map swarm")
        .optional_input("label", "Tag printed by each worker", json!("acc-demo"))
        .root(Node::sequence(
            "pipeline",
            vec![
                Node::shell("plan", r#"sleep 1; printf '["auth-layer","sync-store","diff-viewer"]'"#)
                    .expect_json()
                    .build(),
                Node::gate(
                    "approve_plan",
                    "Ready to fan out 3 parallel workers for {{inputs.label}}?\nSubtasks: {{steps.plan.json}}",
                ),
                Node::retry(
                    "preflight_retry",
                    1,
                    Node::shell(
                        "preflight",
                        r#"if [ "{{retry.attempt}}" = "1" ]; then echo "simulated flaky preflight" >&2; exit 1; else printf "preflight passed on attempt {{retry.attempt}}"; fi"#,
                    )
                    .build(),
                ),
                Node::map(
                    "swarm",
                    "steps.plan.json",
                    Node::shell(
                        "worker",
                        r#"sleep 1; printf "[{{inputs.label}}] completed #{{item_index}} ({{item}})""#,
                    )
                    .build(),
                )
                .max_concurrency(2)
                .build(),
                Node::shell(
                    "summary",
                    r#"printf "All workers finished ({{steps.preflight_retry.text}})""#,
                )
                .build(),
            ],
        ))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

#[cfg(test)]
#[allow(clippy::expect_used, clippy::unwrap_used)]
mod tests {
    use super::*;
    use acc_ssh::Host;
    use acc_sync::SyncStore;
    use acc_sync::host_sync::HostSyncConfig;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn demo_shell_swarm_opens_gate_retries_and_commits_completed_outputs() {
        let sync = SyncEngine::new(SyncStore::default(), HostSyncConfig::default());
        sync.register_host("local", "Local", "localhost", Arc::new(Host::local()))
            .await;

        let flows = FlowManager::new();
        let mut inputs = BTreeMap::new();
        inputs.insert("label".into(), json!("acc-test"));
        let started = flows
            .start(
                sync.clone(),
                ".",
                StartFlowRequest {
                    host_id: "local".into(),
                    cwd: Some(".".into()),
                    preset: Some("demo-shell-swarm".into()),
                    yaml: None,
                    inputs,
                    auto_approve_gates: false,
                    timeout_secs: Some(30),
                },
            )
            .await
            .expect("start demo flow");

        // Wait for the live Gate to open with WaitingForGate status.
        let gate_task_id = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if let Some(flow) = sync.store().read().await.state().flows.get(&started.run_id)
                    && flow.status == FlowStatus::WaitingForGate
                    && let Some(gate) = flow.pending_gates.first()
                {
                    return gate.task_id.clone();
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("gate should open");

        assert!(
            flows
                .resolve_gate(&started.run_id, &gate_task_id, true, None)
                .await
        );

        // Wait for final Completed record with authoritative outputs.
        let finished = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                if let Some(flow) = sync
                    .store()
                    .read()
                    .await
                    .state()
                    .flows
                    .get(&started.run_id)
                    .cloned()
                    && flow.status == FlowStatus::Completed
                {
                    return flow;
                }
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("flow should complete");

        // Confirm no stale background commit overwrites Completed status.
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        let stable = sync
            .store()
            .read()
            .await
            .state()
            .flows
            .get(&started.run_id)
            .cloned()
            .expect("flow still in store");
        assert_eq!(stable.status, FlowStatus::Completed);
        assert!(stable.pending_gates.is_empty());

        let preflight_retry = finished
            .traces
            .iter()
            .find(|t| t.logical_id == "preflight_retry")
            .expect("preflight_retry trace");
        assert_eq!(preflight_retry.attempts, 2);

        let summary = finished
            .traces
            .iter()
            .find(|t| t.logical_id == "summary")
            .expect("summary trace");
        let summary_text = summary.output.as_ref().map(|o| o.text.as_str()).unwrap_or("");
        assert!(
            summary_text.contains("preflight passed on attempt 2"),
            "unexpected summary output: {summary_text:?}"
        );
    }
}
