//! Async workflow runner built on `acc-core` + `acc-ssh` + `tokio`.
//!
//! Enabled by the `runner` crate feature. Drives a sans-IO [`FlowEngine`]
//! against any [`acc_ssh::Host`] (local via `Host::local()` or remote over SSH),
//! dispatching ready actions concurrently in a [`tokio::task::JoinSet`] and
//! reusing [`acc_ssh::ManagedSession`] + [`acc_ssh::WireRecorder`] for agent
//! sessions.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use acc_core::Event;
use acc_core::command::OptionId;
use acc_core::event::{ItemKind, Usage};
use acc_core::item::parse_unified;
use acc_core::session::{LaunchRequest, Session, Update};
use acc_core::shell::quote;
use acc_core::state::{BlockKind, RunState};
use acc_core::worktree::{self, EXIT_CONFLICT};
use acc_ssh::{Host, ManagedSession, PollResult, WireRecorder};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::engine::{
    Action, AgentFailureKind, AgentTask, DiffStats, DiffTask, FlowEngine, FlowSnapshot, FlowStatus, GateTask,
    MergeTask, NodeOutput, NodeTrace, ShellTask, TaskOutcome, TaskResult, WorktreeRef, WorktreeTask,
};
use crate::error::{FlowError, Result};
use crate::spec::{ConflictPolicy, MergeStrategy};

static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

/// Configuration for [`FlowRunner`].
#[derive(Debug, Clone)]
pub struct RunnerConfig {
    /// Absolute working directory on the target host.
    pub cwd: String,
    /// Optional output directory where `flow-run.json` and step artifacts are written.
    pub out_dir: Option<PathBuf>,
    /// Optional per-`step_id` artifact directory overrides (keeps filesystem
    /// layout outside declarative [`crate::Workflow`] specs).
    pub artifact_dirs: BTreeMap<String, PathBuf>,
    /// Write `flow-run.json` into `out_dir` as steps complete (default `true`).
    pub write_report: bool,
    /// Record raw harness wire traffic (`in.ndjson`, `out.ndjson`, `err.txt`,
    /// `events.ndjson`, `unrecognized.ndjson`, `transcript.json`, `spec.json`)
    /// into each agent step's artifact directory.
    pub record_wire: bool,
    /// Keep detached ACC sessions on the host after each step finishes.
    pub keep_sessions: bool,
    /// Fallback per-step timeout when neither the step nor workflow defaults set one.
    pub default_timeout_secs: u64,
    /// Automatically approve [`Action::AwaitGate`] steps without calling a gate handler.
    pub auto_approve_gates: bool,
    /// Emit live [`RunnerEvent::StepSessionUpdate`] hooks while agent steps are running
    /// (tool calls, turns, permissions, state changes, usage updates; default `true`).
    pub emit_step_events: bool,
    /// Also emit high-frequency `Event::ItemDelta` text chunks inside
    /// [`RunnerEvent::StepSessionUpdate`] (default `false`).
    pub emit_step_deltas: bool,
}

impl RunnerConfig {
    pub fn new(cwd: impl Into<String>) -> Self {
        Self {
            cwd: cwd.into(),
            out_dir: None,
            artifact_dirs: BTreeMap::new(),
            write_report: true,
            record_wire: false,
            keep_sessions: false,
            default_timeout_secs: 600,
            auto_approve_gates: false,
            emit_step_events: true,
            emit_step_deltas: false,
        }
    }
}

/// Decision returned by a gate handler.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateDecision {
    pub approved: bool,
    pub feedback: Option<String>,
}

/// Real-time observability events emitted while [`FlowRunner::run`] executes.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum RunnerEvent {
    /// Emitted once when [`FlowRunner::run`] begins executing a workflow.
    FlowStarted {
        run_id: String,
        workflow_name: String,
        at_ms: u64,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        trace_context: BTreeMap<String, String>,
    },
    ActionDispatched {
        task_id: String,
        instance_id: String,
        step_id: String,
        kind: String,
        detail: String,
        at_ms: u64,
    },
    /// Live mid-step session event emitted while an agent step is executing
    /// (controlled by [`RunnerConfig::emit_step_events`] / `emit_step_deltas`).
    StepSessionUpdate {
        task_id: String,
        instance_id: String,
        step_id: String,
        session_id: String,
        at_ms: u64,
        session_event: Box<Event>,
    },
    TaskFinished {
        task_id: String,
        instance_id: String,
        step_id: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure_kind: Option<AgentFailureKind>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        at_ms: u64,
        wall_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<Box<TaskOutcome>>,
    },
    MergeWorktree {
        instance_id: String,
        worktree: String,
        branch: String,
        merged: bool,
        at_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    FlowFinished {
        run_id: String,
        status: FlowStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        at_ms: u64,
        wall_ms: u64,
    },
}

impl RunnerEvent {
    /// Wall-clock timestamp (ms since Unix epoch) when this event was emitted.
    pub fn at_ms(&self) -> u64 {
        match self {
            RunnerEvent::FlowStarted { at_ms, .. }
            | RunnerEvent::ActionDispatched { at_ms, .. }
            | RunnerEvent::StepSessionUpdate { at_ms, .. }
            | RunnerEvent::TaskFinished { at_ms, .. }
            | RunnerEvent::MergeWorktree { at_ms, .. }
            | RunnerEvent::FlowFinished { at_ms, .. } => *at_ms,
        }
    }
}

/// Portable run report written to `flow-run.json` and returned by [`FlowRunner::run`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlowRunReport {
    pub run_id: String,
    pub workflow_name: String,
    pub cwd: String,
    pub status: FlowStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default)]
    pub started_at_ms: u64,
    #[serde(default)]
    pub finished_at_ms: u64,
    pub wall_ms: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub trace_context: BTreeMap<String, String>,
    pub total_cost_usd: f64,
    pub total_input_tokens: u64,
    pub total_output_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<NodeOutput>,
    pub traces: Vec<NodeTrace>,
    pub snapshot: FlowSnapshot,
}

/// Async executor that drives a [`FlowEngine`] over an [`acc_ssh::Host`].
#[derive(Debug)]
pub struct FlowRunner;

impl FlowRunner {
    /// Runs `engine` to completion (or failure) on `host`.
    ///
    /// - `on_event` receives real-time [`RunnerEvent`] notifications.
    /// - `on_gate` is invoked whenever a `Gate` node is reached and
    ///   `config.auto_approve_gates` is `false`.
    pub async fn run<E, G>(
        mut engine: FlowEngine,
        host: Arc<Host>,
        config: RunnerConfig,
        mut on_event: E,
        mut on_gate: G,
    ) -> Result<FlowRunReport>
    where
        E: FnMut(RunnerEvent),
        G: FnMut(&GateTask) -> GateDecision,
    {
        if let Some(dir) = &config.out_dir {
            fs::create_dir_all(dir)
                .map_err(|e| FlowError::Execution(format!("create out dir {}: {e}", dir.display())))?;
        }

        let started_at_ms = now_ms();
        let started = Instant::now();
        let config = Arc::new(config);
        let mut join_set: JoinSet<(String, String, String, u64, TaskOutcome)> = JoinSet::new();
        let (step_ev_tx, mut step_ev_rx) = mpsc::unbounded_channel::<RunnerEvent>();

        on_event(RunnerEvent::FlowStarted {
            run_id: engine.run_id().to_owned(),
            workflow_name: engine.workflow().name.clone(),
            at_ms: started_at_ms,
            trace_context: engine.trace_context().clone(),
        });

        loop {
            let poll_ts = now_ms();
            let actions = engine.poll_at(poll_ts);
            let mut did_sync_progress = false;
            for action in actions {
                let (kind, detail) = describe_action(&action);
                let step_id = action.step_id().to_owned();
                on_event(RunnerEvent::ActionDispatched {
                    task_id: action.task_id().to_owned(),
                    instance_id: action.instance_id().to_owned(),
                    step_id,
                    kind: kind.to_owned(),
                    detail,
                    at_ms: poll_ts,
                });

                match action {
                    Action::AwaitGate(gate) => {
                        let t0 = Instant::now();
                        let decision = if config.auto_approve_gates {
                            GateDecision {
                                approved: true,
                                feedback: Some("auto-approved".to_owned()),
                            }
                        } else {
                            on_gate(&gate)
                        };
                        let wall_ms = elapsed_ms(t0);
                        let done_ms = now_ms();
                        let outcome = TaskOutcome::GateResolved {
                            approved: decision.approved,
                            feedback: decision.feedback,
                        };
                        let (ok, failure_kind, err) = outcome_summary(&outcome);
                        engine.complete_at(
                            TaskResult {
                                task_id: gate.task_id.clone(),
                                outcome: outcome.clone(),
                            },
                            done_ms,
                        )?;
                        on_event(RunnerEvent::TaskFinished {
                            task_id: gate.task_id,
                            instance_id: gate.instance_id,
                            step_id: gate.step_id,
                            ok,
                            failure_kind,
                            error: err,
                            at_ms: done_ms,
                            wall_ms,
                            outcome: Some(Box::new(outcome)),
                        });
                        persist_report(&engine, &config, started_at_ms, started);
                        did_sync_progress = true;
                    }
                    Action::PrepareWorktree(task) => {
                        let h = host.clone();
                        let cfg = config.clone();
                        let tid = task.task_id.clone();
                        let inst = task.instance_id.clone();
                        let sid = task.step_id.clone();
                        join_set.spawn(async move {
                            let t0 = Instant::now();
                            let outcome = execute_worktree_task(h, cfg, task).await;
                            (tid, inst, sid, elapsed_ms(t0), outcome)
                        });
                    }
                    Action::CaptureDiff(task) => {
                        let h = host.clone();
                        let cfg = config.clone();
                        let tid = task.task_id.clone();
                        let inst = task.instance_id.clone();
                        let sid = task.step_id.clone();
                        join_set.spawn(async move {
                            let t0 = Instant::now();
                            let outcome = execute_diff_task(h, cfg, task).await;
                            (tid, inst, sid, elapsed_ms(t0), outcome)
                        });
                    }
                    Action::RunAgent(task) => {
                        let h = host.clone();
                        let cfg = config.clone();
                        let ev_tx = step_ev_tx.clone();
                        let tid = task.task_id.clone();
                        let inst = task.instance_id.clone();
                        let sid = task.step_id.clone();
                        join_set.spawn(async move {
                            let t0 = Instant::now();
                            let outcome = execute_agent_task(h, cfg, *task, ev_tx).await;
                            (tid, inst, sid, elapsed_ms(t0), outcome)
                        });
                    }
                    Action::RunShell(task) => {
                        let h = host.clone();
                        let cfg = config.clone();
                        let tid = task.task_id.clone();
                        let inst = task.instance_id.clone();
                        let sid = task.step_id.clone();
                        join_set.spawn(async move {
                            let t0 = Instant::now();
                            let outcome = execute_shell_task(h, cfg, task).await;
                            (tid, inst, sid, elapsed_ms(t0), outcome)
                        });
                    }
                    Action::MergeWorktrees(task) => {
                        let h = host.clone();
                        let tid = task.task_id.clone();
                        let inst = task.instance_id.clone();
                        let sid = task.step_id.clone();
                        let t0 = Instant::now();
                        let (outcome, merge_events) = execute_merge_task(h, task).await;
                        for ev in merge_events {
                            on_event(ev);
                        }
                        let wall_ms = elapsed_ms(t0);
                        let done_ms = now_ms();
                        let (ok, failure_kind, err) = outcome_summary(&outcome);
                        engine.complete_at(
                            TaskResult {
                                task_id: tid.clone(),
                                outcome: outcome.clone(),
                            },
                            done_ms,
                        )?;
                        on_event(RunnerEvent::TaskFinished {
                            task_id: tid,
                            instance_id: inst,
                            step_id: sid,
                            ok,
                            failure_kind,
                            error: err,
                            at_ms: done_ms,
                            wall_ms,
                            outcome: Some(Box::new(outcome)),
                        });
                        persist_report(&engine, &config, started_at_ms, started);
                        did_sync_progress = true;
                    }
                }
            }

            while let Ok(ev) = step_ev_rx.try_recv() {
                on_event(ev);
            }

            if engine.is_finished() && join_set.is_empty() {
                break;
            }

            if join_set.is_empty() {
                if did_sync_progress {
                    continue;
                }
                return Err(FlowError::Execution(
                    "workflow stalled with no in-flight tasks".to_owned(),
                ));
            }

            let joined = loop {
                tokio::select! {
                    biased;
                    Some(ev) = step_ev_rx.recv() => {
                        on_event(ev);
                    }
                    next = join_set.join_next() => {
                        break next;
                    }
                }
            };

            while let Ok(ev) = step_ev_rx.try_recv() {
                on_event(ev);
            }

            if let Some(joined) = joined {
                let (task_id, instance_id, step_id, wall_ms, outcome) =
                    joined.map_err(|e| FlowError::Execution(format!("worker task failed: {e}")))?;
                let done_ms = now_ms();
                let (ok, failure_kind, err) = outcome_summary(&outcome);
                engine.complete_at(
                    TaskResult {
                        task_id: task_id.clone(),
                        outcome: outcome.clone(),
                    },
                    done_ms,
                )?;
                on_event(RunnerEvent::TaskFinished {
                    task_id,
                    instance_id,
                    step_id,
                    ok,
                    failure_kind,
                    error: err,
                    at_ms: done_ms,
                    wall_ms,
                    outcome: Some(Box::new(outcome)),
                });
                persist_report(&engine, &config, started_at_ms, started);
            }
        }

        let report = build_report(&engine, &config, started_at_ms, started);
        if config.write_report
            && let Some(dir) = &config.out_dir
        {
            write_report(dir, &report)?;
        }
        on_event(RunnerEvent::FlowFinished {
            run_id: report.run_id.clone(),
            status: report.status.clone(),
            error: report.error.clone(),
            at_ms: report.finished_at_ms,
            wall_ms: report.wall_ms,
        });
        Ok(report)
    }
}

/// Returns `(artifact_dir, is_explicit)` for a step.
fn resolve_artifact_dir(config: &RunnerConfig, step_id: &str, task_id: &str) -> (Option<PathBuf>, bool) {
    if let Some(explicit) = config.artifact_dirs.get(step_id) {
        return (Some(explicit.clone()), true);
    }
    (
        config.out_dir.as_ref().map(|d| d.join("steps").join(task_id)),
        false,
    )
}

async fn execute_worktree_task(
    host: Arc<Host>,
    config: Arc<RunnerConfig>,
    task: WorktreeTask,
) -> TaskOutcome {
    let script = worktree::add_script_with(
        &config.cwd,
        &task.name,
        task.base.as_deref(),
        task.branch.as_deref(),
        task.fetch,
    );
    match host.exec(&script, b"").await {
        Ok(out) if out.code == Some(0) => {
            let stdout = out.stdout_str();
            match worktree::parse_add(&stdout) {
                Some((dir, branch)) => TaskOutcome::WorktreePrepared {
                    worktree: WorktreeRef {
                        name: task.name,
                        branch,
                        cwd: Some(dir),
                    },
                },
                None => TaskOutcome::WorktreeFailed {
                    error: format!("could not parse worktree add output: {}", stdout.trim()),
                },
            }
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr);
            TaskOutcome::WorktreeFailed {
                error: format!(
                    "create worktree {} failed (exit {:?}): {}",
                    task.name,
                    out.code,
                    stderr.trim()
                ),
            }
        }
        Err(e) => TaskOutcome::WorktreeFailed {
            error: format!("create worktree {}: {e}", task.name),
        },
    }
}

async fn execute_diff_task(host: Arc<Host>, config: Arc<RunnerConfig>, task: DiffTask) -> TaskOutcome {
    let (artifact_dir, _) = resolve_artifact_dir(&config, &task.step_id, &task.task_id);
    if let Some(dir) = &artifact_dir {
        let _ = fs::create_dir_all(dir);
    }
    let diff = capture_worktree_diff(&host, &task.worktree.name, artifact_dir.as_deref()).await;
    TaskOutcome::DiffCaptured { diff }
}

async fn execute_agent_task(
    host: Arc<Host>,
    config: Arc<RunnerConfig>,
    task: AgentTask,
    ev_tx: mpsc::UnboundedSender<RunnerEvent>,
) -> TaskOutcome {
    let started = Instant::now();
    let (artifact_dir, is_explicit) = resolve_artifact_dir(&config, &task.step_id, &task.task_id);
    if let Some(dir) = &artifact_dir {
        let _ = fs::create_dir_all(dir);
    }

    let step_cwd = task
        .worktree
        .as_ref()
        .and_then(|w| w.cwd.clone())
        .unwrap_or_else(|| config.cwd.clone());

    let session_id = new_session_id(&task.step_id);
    let req = LaunchRequest {
        harness: Some(task.harness),
        cwd: step_cwd,
        model: task.model.clone(),
        permission: task.permission.clone(),
        agent: task.agent.clone(),
        title: Some(format!("flow:{}", task.instance_id)),
        prompt: Some(task.prompt.clone()),
        attachments: task.attachments.clone(),
        labels: task.labels.clone(),
        launcher: task.launcher.clone(),
        worktree: task.worktree.as_ref().map(|w| w.name.clone()),
        sandbox: task.sandbox.clone(),
        require_sandbox: task.require_sandbox,
        system_prompt: task.system_prompt.clone(),
        ask_for_plan: task.ask_for_plan,
        spend_cap: task.spend_cap,
        account: task.account.clone(),
        ..LaunchRequest::default()
    };

    let recorder = if config.record_wire {
        artifact_dir.as_ref().and_then(|dir| {
            let rec_dir = if is_explicit { dir.join("acc") } else { dir.clone() };
            WireRecorder::create(rec_dir).ok()
        })
    } else {
        None
    };

    let mut managed = match ManagedSession::launch(host, &session_id, req, "acc-flow", recorder).await {
        Ok(m) => m,
        Err(err) => {
            return TaskOutcome::AgentFailed {
                error: err,
                kind: AgentFailureKind::Error,
                session_id: Some(session_id),
                resolved_model: None,
                turns: 0,
                duration_ms: elapsed_ms(started),
                usage: None,
            };
        }
    };

    if let Some(pol) = task.policy.clone() {
        let updates = managed.session_mut().set_policy(Some(pol));
        if let Some(rec) = managed.recorder_mut() {
            rec.record_updates(&updates);
        }
        if let Err(err) = managed.flush_transmit().await {
            let _ = managed.stop_all().await;
            if !config.keep_sessions {
                let _ = managed.remove_all().await;
            }
            return TaskOutcome::AgentFailed {
                error: err,
                kind: AgentFailureKind::Error,
                session_id: Some(session_id),
                resolved_model: None,
                turns: 0,
                duration_ms: elapsed_ms(started),
                usage: None,
            };
        }
    }

    let timeout_secs = task.timeout_secs.unwrap_or(config.default_timeout_secs);
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut saw_turn_completed = false;
    let mut fatal_error: Option<String> = None;
    let mut failure_kind = AgentFailureKind::Error;
    let mut started_model: Option<String> = None;

    loop {
        let now = Instant::now();
        if now >= deadline {
            fatal_error = Some(format!("timed out after {timeout_secs}s"));
            failure_kind = AgentFailureKind::TimedOut;
            break;
        }
        let rem = deadline.saturating_duration_since(now);
        match managed.next(Some(rem)).await {
            Ok(PollResult::Updates(updates)) => {
                forward_step_updates(&config, &task, &session_id, &updates, &ev_tx);
                if check_updates(
                    &updates,
                    &mut saw_turn_completed,
                    &mut fatal_error,
                    &mut failure_kind,
                    &mut started_model,
                ) {
                    break;
                }
            }
            Ok(PollResult::Exited(code, updates)) => {
                forward_step_updates(&config, &task, &session_id, &updates, &ev_tx);
                check_updates(
                    &updates,
                    &mut saw_turn_completed,
                    &mut fatal_error,
                    &mut failure_kind,
                    &mut started_model,
                );
                if !saw_turn_completed && fatal_error.is_none() && code != Some(0) {
                    fatal_error = Some(format!(
                        "harness exited with code {}",
                        code.map_or_else(|| "signal".to_owned(), |c| c.to_string())
                    ));
                }
                break;
            }
            Ok(PollResult::TimedOut) => {
                fatal_error = Some(format!("timed out after {timeout_secs}s"));
                failure_kind = AgentFailureKind::TimedOut;
                break;
            }
            Err(err) => {
                fatal_error = Some(err);
                break;
            }
        }
    }

    managed.capture_stderr_to_recorder().await;

    let resolved_model = managed
        .session()
        .options()
        .iter()
        .find(|o| o.id == OptionId::Model)
        .and_then(|o| o.current.clone())
        .or(started_model)
        .or_else(|| managed.session().spec().model.clone());
    let turns = managed
        .session()
        .transcript()
        .items()
        .iter()
        .filter(|i| i.kind == ItemKind::AgentMessage)
        .count();
    let text = extract_assistant_text(managed.session());
    let usage = non_empty_usage(managed.session().usage());
    let duration_ms = elapsed_ms(started);

    if !managed.is_exited() {
        let _ = managed.stop_all().await;
    }
    if !config.keep_sessions {
        let _ = managed.remove_all().await;
    }

    if let Some(error) = fatal_error {
        return TaskOutcome::AgentFailed {
            error,
            kind: failure_kind,
            session_id: Some(session_id),
            resolved_model,
            turns,
            duration_ms,
            usage,
        };
    }

    TaskOutcome::AgentCompleted {
        text,
        session_id: Some(session_id),
        resolved_model,
        turns,
        duration_ms,
        usage,
    }
}

async fn capture_worktree_diff(
    host: &Host,
    worktree_name: &str,
    artifact_dir: Option<&Path>,
) -> Option<DiffStats> {
    let diff_script = worktree::diff_script(worktree_name);
    let out = host.exec(&diff_script, b"").await.ok()?;
    if out.code != Some(0) {
        return None;
    }
    let text = out.stdout_str();
    let parsed = parse_unified(&text, "");
    let added: usize = parsed.iter().map(|f| f.added as usize).sum();
    let removed: usize = parsed.iter().map(|f| f.removed as usize).sum();
    let files = parsed.len();
    let path = artifact_dir.and_then(|dir| {
        let p = dir.join("diff.patch");
        fs::write(&p, &text)
            .ok()
            .map(|()| p.to_string_lossy().into_owned())
    });
    Some(DiffStats {
        files,
        added,
        removed,
        path,
    })
}

async fn execute_shell_task(host: Arc<Host>, config: Arc<RunnerConfig>, task: ShellTask) -> TaskOutcome {
    let (artifact_dir, is_explicit) = resolve_artifact_dir(&config, &task.step_id, &task.task_id);
    if let Some(dir) = &artifact_dir {
        let _ = fs::create_dir_all(dir);
    }

    let dir = task
        .worktree
        .as_ref()
        .and_then(|w| w.cwd.as_deref())
        .unwrap_or(&config.cwd);

    let mut script = format!(
        "cd {} || exit 2\nexport ACC_FLOW_STEP={}\nexport ACC_FLOW_WORKTREE={}\n",
        quote(dir),
        quote(&task.step_id),
        quote(task.worktree.as_ref().map_or("", |w| w.name.as_str())),
    );
    if let Some(art) = &artifact_dir {
        script.push_str(&format!(
            "export ACC_FLOW_OUT={}\n",
            quote(&art.to_string_lossy())
        ));
    }
    for (k, v) in &task.env {
        if !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            script.push_str(&format!("export {k}={}\n", quote(v)));
        }
    }
    script.push_str(&task.command);
    script.push('\n');

    let timeout_secs = task.timeout_secs.unwrap_or(config.default_timeout_secs);
    let started = Instant::now();
    let res = tokio::time::timeout(Duration::from_secs(timeout_secs), host.exec(&script, b"")).await;
    let duration_ms = elapsed_ms(started);

    let write_logs = |stdout: &[u8], stderr: &[u8]| -> (Option<String>, Option<String>) {
        let Some(dir) = &artifact_dir else {
            return (None, None);
        };
        let (out_name, err_name) = if is_explicit {
            (
                format!("{}.stdout.log", task.step_id),
                format!("{}.stderr.log", task.step_id),
            )
        } else {
            ("stdout.log".to_owned(), "stderr.log".to_owned())
        };
        let out_p = dir.join(out_name);
        let err_p = dir.join(err_name);
        let _ = fs::write(&out_p, stdout);
        let _ = fs::write(&err_p, stderr);
        (
            Some(out_p.to_string_lossy().into_owned()),
            Some(err_p.to_string_lossy().into_owned()),
        )
    };

    match res {
        Ok(Ok(out)) => {
            let (stdout_path, stderr_path) = write_logs(&out.stdout, &out.stderr);
            TaskOutcome::ShellCompleted {
                stdout: out.stdout_str(),
                stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
                exit_code: out.code.and_then(|c| i32::try_from(c).ok()),
                timed_out: false,
                duration_ms,
                stdout_path,
                stderr_path,
            }
        }
        Ok(Err(e)) => {
            let msg = e.to_string();
            let (stdout_path, stderr_path) = write_logs(b"", msg.as_bytes());
            TaskOutcome::ShellCompleted {
                stdout: String::new(),
                stderr: msg,
                exit_code: None,
                timed_out: false,
                duration_ms,
                stdout_path,
                stderr_path,
            }
        }
        Err(_) => {
            let msg = format!("shell command timed out after {timeout_secs}s\n");
            let (stdout_path, stderr_path) = write_logs(b"", msg.as_bytes());
            TaskOutcome::ShellCompleted {
                stdout: String::new(),
                stderr: msg.trim().to_owned(),
                exit_code: Some(124),
                timed_out: true,
                duration_ms,
                stdout_path,
                stderr_path,
            }
        }
    }
}

async fn execute_merge_task(host: Arc<Host>, task: MergeTask) -> (TaskOutcome, Vec<RunnerEvent>) {
    let squash = task.strategy == MergeStrategy::Squash;
    let mut merged = Vec::new();
    let mut skipped = Vec::new();
    let mut events = Vec::new();

    for wt in &task.worktrees {
        let msg = format!("acc-flow({}): merge {}", task.step_id, wt.branch);
        let script = worktree::merge_script(&wt.name, &msg, squash);
        match host.exec(&script, b"").await {
            Ok(out) if out.code == Some(0) => {
                merged.push(wt.branch.clone());
                events.push(RunnerEvent::MergeWorktree {
                    instance_id: task.instance_id.clone(),
                    worktree: wt.name.clone(),
                    branch: wt.branch.clone(),
                    merged: true,
                    at_ms: now_ms(),
                    error: None,
                });
            }
            Ok(out) if out.code == Some(EXIT_CONFLICT) => {
                let err = format!("git merge conflict on branch {}", wt.branch);
                events.push(RunnerEvent::MergeWorktree {
                    instance_id: task.instance_id.clone(),
                    worktree: wt.name.clone(),
                    branch: wt.branch.clone(),
                    merged: false,
                    at_ms: now_ms(),
                    error: Some(err.clone()),
                });
                skipped.push(wt.branch.clone());
                if task.on_conflict == ConflictPolicy::Fail {
                    return (
                        TaskOutcome::MergeCompleted {
                            merged,
                            skipped,
                            error: Some(err),
                        },
                        events,
                    );
                }
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
                let err = format!(
                    "merge worktree {} failed (exit {:?}): {stderr}",
                    wt.name, out.code
                );
                events.push(RunnerEvent::MergeWorktree {
                    instance_id: task.instance_id.clone(),
                    worktree: wt.name.clone(),
                    branch: wt.branch.clone(),
                    merged: false,
                    at_ms: now_ms(),
                    error: Some(err.clone()),
                });
                skipped.push(wt.branch.clone());
                if task.on_conflict == ConflictPolicy::Fail {
                    return (
                        TaskOutcome::MergeCompleted {
                            merged,
                            skipped,
                            error: Some(err),
                        },
                        events,
                    );
                }
            }
            Err(e) => {
                let err = format!("merge worktree {}: {e}", wt.name);
                events.push(RunnerEvent::MergeWorktree {
                    instance_id: task.instance_id.clone(),
                    worktree: wt.name.clone(),
                    branch: wt.branch.clone(),
                    merged: false,
                    at_ms: now_ms(),
                    error: Some(err.clone()),
                });
                return (
                    TaskOutcome::MergeCompleted {
                        merged,
                        skipped,
                        error: Some(err),
                    },
                    events,
                );
            }
        }
    }

    (
        TaskOutcome::MergeCompleted {
            merged,
            skipped,
            error: None,
        },
        events,
    )
}

fn forward_step_updates(
    config: &RunnerConfig,
    task: &AgentTask,
    session_id: &str,
    updates: &[Update],
    ev_tx: &mpsc::UnboundedSender<RunnerEvent>,
) {
    if !config.emit_step_events {
        return;
    }
    let at_ms = now_ms();
    for update in updates {
        if !config.emit_step_deltas && matches!(update.event, Event::ItemDelta { .. }) {
            continue;
        }
        let _ = ev_tx.send(RunnerEvent::StepSessionUpdate {
            task_id: task.task_id.clone(),
            instance_id: task.instance_id.clone(),
            step_id: task.step_id.clone(),
            session_id: session_id.to_owned(),
            at_ms,
            session_event: Box::new(update.event.clone()),
        });
    }
}

fn check_updates(
    updates: &[Update],
    saw_turn_completed: &mut bool,
    fatal_error: &mut Option<String>,
    failure_kind: &mut AgentFailureKind,
    started_model: &mut Option<String>,
) -> bool {
    for u in updates {
        match &u.event {
            Event::SessionStarted { model: Some(m), .. } if !m.trim().is_empty() => {
                *started_model = Some(m.clone());
            }
            Event::AuthRequired { message, .. } => {
                *fatal_error = Some(message.clone());
                *failure_kind = AgentFailureKind::AuthRequired;
                return true;
            }
            Event::StateChanged(st) => match st.state {
                RunState::Blocked {
                    kind: BlockKind::Auth,
                } => {
                    *fatal_error = Some(
                        st.message
                            .clone()
                            .unwrap_or_else(|| "authentication required".to_owned()),
                    );
                    *failure_kind = AgentFailureKind::AuthRequired;
                    return true;
                }
                RunState::Error if fatal_error.is_none() => {
                    *fatal_error = Some(
                        st.message
                            .clone()
                            .unwrap_or_else(|| "harness reported error state".to_owned()),
                    );
                }
                _ => {}
            },
            Event::TurnCompleted if !u.replay => {
                *saw_turn_completed = true;
                return true;
            }
            _ => {}
        }
    }
    false
}

fn extract_assistant_text(session: &Session) -> String {
    let messages: Vec<&str> = session
        .transcript()
        .top_level()
        .filter(|item| item.kind == ItemKind::AgentMessage)
        .map(|item| item.text.trim())
        .filter(|t| !t.is_empty())
        .collect();
    if let Some(last) = messages.last() {
        (*last).to_owned()
    } else {
        String::new()
    }
}

fn non_empty_usage(u: &Usage) -> Option<Usage> {
    if u.input_tokens.is_some() || u.output_tokens.is_some() || u.cost_usd.is_some() || u.other_cost.is_some()
    {
        Some(u.clone())
    } else {
        None
    }
}

fn describe_action(action: &Action) -> (&'static str, String) {
    match action {
        Action::PrepareWorktree(t) => ("worktree", t.name.clone()),
        Action::CaptureDiff(t) => ("diff", t.worktree.name.clone()),
        Action::RunAgent(t) => {
            let model = t.model.as_deref().map(|m| format!(":{m}")).unwrap_or_default();
            ("agent", format!("{}{model}", t.harness.display_name()))
        }
        Action::RunShell(t) => ("shell", clip_tail(&t.command, 80)),
        Action::MergeWorktrees(t) => (
            "merge",
            format!("{} worktree(s) ({:?})", t.worktrees.len(), t.strategy),
        ),
        Action::AwaitGate(t) => ("gate", clip_tail(&t.prompt, 80)),
    }
}

fn outcome_summary(outcome: &TaskOutcome) -> (bool, Option<AgentFailureKind>, Option<String>) {
    match outcome {
        TaskOutcome::WorktreePrepared { .. } | TaskOutcome::DiffCaptured { .. } => (true, None, None),
        TaskOutcome::WorktreeFailed { error } => (false, Some(AgentFailureKind::Error), Some(error.clone())),
        TaskOutcome::AgentCompleted { .. } => (true, None, None),
        TaskOutcome::AgentFailed { error, kind, .. } => (false, Some(*kind), Some(error.clone())),
        TaskOutcome::ShellCompleted {
            exit_code,
            stderr,
            timed_out,
            ..
        } => {
            if *exit_code == Some(0) && !timed_out {
                (true, None, None)
            } else if *timed_out {
                (false, None, Some(stderr.trim().to_owned()))
            } else {
                (
                    false,
                    None,
                    Some(format!("exit {exit_code:?}: {}", stderr.trim())),
                )
            }
        }
        TaskOutcome::MergeCompleted { error, .. } => (error.is_none(), None, error.clone()),
        TaskOutcome::GateResolved { approved, feedback } => (
            *approved,
            None,
            (!approved).then(|| feedback.clone().unwrap_or_else(|| "rejected at gate".to_owned())),
        ),
    }
}

fn build_report(
    engine: &FlowEngine,
    config: &RunnerConfig,
    started_at_ms: u64,
    started: Instant,
) -> FlowRunReport {
    let finished_at_ms = now_ms();
    let traces = engine.traces();
    let mut total_cost_usd = 0.0_f64;
    let mut total_input_tokens = 0_u64;
    let mut total_output_tokens = 0_u64;
    for tr in &traces {
        if let Some(u) = tr.output.as_ref().and_then(|o| o.usage.as_ref()) {
            if let Some(c) = u.cost_usd {
                total_cost_usd += c;
            }
            if let Some(i) = u.input_tokens {
                total_input_tokens = total_input_tokens.saturating_add(i);
            }
            if let Some(o) = u.output_tokens {
                total_output_tokens = total_output_tokens.saturating_add(o);
            }
        }
    }
    FlowRunReport {
        run_id: engine.run_id().to_owned(),
        workflow_name: engine.workflow().name.clone(),
        cwd: config.cwd.clone(),
        status: engine.status(),
        error: engine.error().map(str::to_owned),
        started_at_ms,
        finished_at_ms,
        wall_ms: elapsed_ms(started),
        trace_context: engine.trace_context().clone(),
        total_cost_usd,
        total_input_tokens,
        total_output_tokens,
        output: engine.output().cloned(),
        traces,
        snapshot: engine.snapshot(),
    }
}

fn persist_report(engine: &FlowEngine, config: &RunnerConfig, started_at_ms: u64, started: Instant) {
    if config.write_report
        && let Some(dir) = &config.out_dir
    {
        let report = build_report(engine, config, started_at_ms, started);
        let _ = write_report(dir, &report);
    }
}

fn write_report(dir: &Path, report: &FlowRunReport) -> Result<()> {
    let json = serde_json::to_string_pretty(report)
        .map_err(|e| FlowError::Execution(format!("serialize flow-run.json: {e}")))?;
    let tmp = dir.join("flow-run.json.tmp");
    let dst = dir.join("flow-run.json");
    fs::write(&tmp, json).map_err(|e| FlowError::Execution(format!("write {}: {e}", tmp.display())))?;
    fs::rename(&tmp, &dst).map_err(|e| FlowError::Execution(format!("rename {}: {e}", dst.display())))?;
    Ok(())
}

fn new_session_id(step_id: &str) -> String {
    let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
    let ts = now_ms() % 1_000_000_000;
    let clean: String = step_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(20)
        .collect();
    format!("fl-{clean}-{ts:x}-{seq}")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn clip_tail(s: &str, max_chars: usize) -> String {
    let total = s.chars().count();
    if total <= max_chars {
        s.to_owned()
    } else {
        let skip = total.saturating_sub(max_chars);
        let tail: String = s.chars().skip(skip).collect();
        format!("…{tail}")
    }
}
