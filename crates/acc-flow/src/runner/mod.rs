//! Async workflow runner built on `acc-core` + `acc-ssh` + `tokio`.
//!
//! Enabled by the `runner` crate feature. Split into focused submodules:
//! - [`mod@self`]: config, [`RunnerEvent`], [`FlowRunReport`], and [`FlowRunner`] scheduler loop.
//! - [`exec_agent`]: ACC harness session execution and live mid-step update forwarding.
//! - [`exec_shell`]: host POSIX shell step execution and log capture.
//! - [`exec_git`]: isolated git worktree creation, unified diff capture, and merging.
//! - [`report`]: `flow-run.json` report building and atomic persistence.

mod exec_agent;
mod exec_git;
mod exec_shell;
mod report;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use acc_core::Event;
use acc_ssh::Host;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinSet;

use crate::engine::{
    Action, AgentFailureKind, FlowEngine, FlowSnapshot, FlowStatus, GateTask, NodeOutput, NodeTrace,
    TaskOutcome, TaskResult,
};
use crate::error::{FlowError, Result};

use exec_agent::execute_agent_task;
use exec_git::{execute_diff_task, execute_merge_task, execute_worktree_task};
use exec_shell::{clip_tail, execute_shell_task};
use report::{build_report, persist_report, write_report};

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
pub(super) fn resolve_artifact_dir(
    config: &RunnerConfig,
    step_id: &str,
    task_id: &str,
) -> (Option<PathBuf>, bool) {
    if let Some(explicit) = config.artifact_dirs.get(step_id) {
        return (Some(explicit.clone()), true);
    }
    (
        config.out_dir.as_ref().map(|d| d.join("steps").join(task_id)),
        false,
    )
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

pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

pub(super) fn elapsed_ms(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}
