//! Async workflow runner built on `acc-core` + `acc-ssh` + `tokio`.
//!
//! Enabled by the `runner` crate feature. Drives a sans-IO [`FlowEngine`]
//! against any [`acc_ssh::Host`] (local via `Host::local()` or remote over SSH),
//! dispatching ready actions concurrently in a [`tokio::task::JoinSet`],
//! provisioning isolated git worktrees, capturing diffs and wire recordings,
//! running optional per-step verification commands, merging branches, and
//! persisting a portable `flow-run.json` bundle.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use acc_core::Event;
use acc_core::command::OptionId;
use acc_core::detached::{EXIT_NO_SANDBOX, EXIT_NOT_RUNNING, SessionDir, parse_sandbox};
use acc_core::event::{ItemKind, Usage};
use acc_core::item::parse_unified;
use acc_core::sandbox::Applied;
use acc_core::session::{LaunchRequest, Session, Update};
use acc_core::shell::quote;
use acc_core::state::{BlockKind, RunState};
use acc_core::worktree::{self, EXIT_CONFLICT};
use acc_ssh::{Detached, Host, Read};
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;

use crate::engine::{
    Action, AgentFailureKind, AgentTask, DiffStats, FlowEngine, FlowSnapshot, FlowStatus, GateTask,
    MergeTask, NodeOutput, NodeTrace, ShellTask, TaskOutcome, TaskResult, VerifyReport, WorktreeRef,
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
    /// Write `flow-run.json` into `out_dir` as steps complete (default `true`).
    pub write_report: bool,
    /// Record raw harness wire traffic (`in.ndjson`, `out.ndjson`, `err.txt`,
    /// `events.ndjson`, `unrecognized.ndjson`, `transcript.json`, `spec.json`)
    /// into each step's artifact directory (or `<out_dir>/steps/<task_id>/`).
    pub record_wire: bool,
    /// Keep detached ACC sessions on the host after each step finishes.
    pub keep_sessions: bool,
    /// Fallback per-step timeout when neither the step nor workflow defaults set one.
    pub default_timeout_secs: u64,
    /// Automatically approve [`Action::AwaitGate`] steps without calling a gate handler.
    pub auto_approve_gates: bool,
}

impl RunnerConfig {
    pub fn new(cwd: impl Into<String>) -> Self {
        Self {
            cwd: cwd.into(),
            out_dir: None,
            write_report: true,
            record_wire: false,
            keep_sessions: false,
            default_timeout_secs: 600,
            auto_approve_gates: false,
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
    ActionDispatched {
        task_id: String,
        instance_id: String,
        step_id: String,
        kind: String,
        detail: String,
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
        wall_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<Box<TaskOutcome>>,
    },
    MergeWorktree {
        instance_id: String,
        worktree: String,
        branch: String,
        merged: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    FlowFinished {
        run_id: String,
        status: FlowStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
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
    pub wall_ms: u64,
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

        let started = Instant::now();
        let config = Arc::new(config);
        let mut join_set: JoinSet<(String, String, String, u64, TaskOutcome)> = JoinSet::new();

        loop {
            let actions = engine.poll();
            let mut did_sync_progress = false;
            for action in actions {
                let (kind, detail) = describe_action(&action);
                let step_id = action_step_id(&action).to_owned();
                on_event(RunnerEvent::ActionDispatched {
                    task_id: action.task_id().to_owned(),
                    instance_id: action.instance_id().to_owned(),
                    step_id: step_id.clone(),
                    kind: kind.to_owned(),
                    detail,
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
                        let outcome = TaskOutcome::GateResolved {
                            approved: decision.approved,
                            feedback: decision.feedback,
                        };
                        let (ok, failure_kind, err) = outcome_summary(&outcome);
                        engine.complete(TaskResult {
                            task_id: gate.task_id.clone(),
                            outcome: outcome.clone(),
                        })?;
                        on_event(RunnerEvent::TaskFinished {
                            task_id: gate.task_id,
                            instance_id: gate.instance_id,
                            step_id: gate.step_id,
                            ok,
                            failure_kind,
                            error: err,
                            wall_ms,
                            outcome: Some(Box::new(outcome)),
                        });
                        persist_report(&engine, &config, started);
                        did_sync_progress = true;
                    }
                    Action::RunAgent(task) => {
                        let h = host.clone();
                        let cfg = config.clone();
                        let tid = task.task_id.clone();
                        let inst = task.instance_id.clone();
                        let sid = task.step_id.clone();
                        join_set.spawn(async move {
                            let t0 = Instant::now();
                            let outcome = execute_agent_task(h, cfg, *task).await;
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
                        let (ok, failure_kind, err) = outcome_summary(&outcome);
                        engine.complete(TaskResult {
                            task_id: tid.clone(),
                            outcome: outcome.clone(),
                        })?;
                        on_event(RunnerEvent::TaskFinished {
                            task_id: tid,
                            instance_id: inst,
                            step_id: sid,
                            ok,
                            failure_kind,
                            error: err,
                            wall_ms,
                            outcome: Some(Box::new(outcome)),
                        });
                        persist_report(&engine, &config, started);
                        did_sync_progress = true;
                    }
                }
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

            if let Some(joined) = join_set.join_next().await {
                let (task_id, instance_id, step_id, wall_ms, outcome) =
                    joined.map_err(|e| FlowError::Execution(format!("worker task failed: {e}")))?;
                let (ok, failure_kind, err) = outcome_summary(&outcome);
                engine.complete(TaskResult {
                    task_id: task_id.clone(),
                    outcome: outcome.clone(),
                })?;
                on_event(RunnerEvent::TaskFinished {
                    task_id,
                    instance_id,
                    step_id,
                    ok,
                    failure_kind,
                    error: err,
                    wall_ms,
                    outcome: Some(Box::new(outcome)),
                });
                persist_report(&engine, &config, started);
            }
        }

        let report = build_report(&engine, &config, started);
        if config.write_report
            && let Some(dir) = &config.out_dir
        {
            write_report(dir, &report)?;
        }
        on_event(RunnerEvent::FlowFinished {
            run_id: report.run_id.clone(),
            status: report.status.clone(),
            error: report.error.clone(),
        });
        Ok(report)
    }
}

fn step_artifact_dir(config: &RunnerConfig, task: &AgentTask) -> Option<PathBuf> {
    if let Some(explicit) = &task.artifact_dir {
        let p = PathBuf::from(explicit);
        return if p.is_absolute() {
            Some(p)
        } else {
            config.out_dir.as_ref().map(|d| d.join(&p)).or(Some(p))
        };
    }
    config
        .out_dir
        .as_ref()
        .map(|d| d.join("steps").join(&task.task_id))
}

async fn execute_agent_task(host: Arc<Host>, config: Arc<RunnerConfig>, task: AgentTask) -> TaskOutcome {
    let artifact_dir = step_artifact_dir(&config, &task);
    if let Some(dir) = &artifact_dir {
        let _ = fs::create_dir_all(dir);
    }

    // 1. Resolve working directory (isolated worktree, inherited worktree, or base cwd).
    let (step_cwd, worktree_ref) = if let Some(plan) = &task.isolated_worktree {
        let script = worktree::add_script_with(
            &config.cwd,
            &plan.name,
            plan.base.as_deref(),
            plan.branch.as_deref(),
            plan.fetch,
        );
        match host.exec(&script, b"").await {
            Ok(out) if out.code == Some(0) => {
                let stdout = out.stdout_str();
                match worktree::parse_add(&stdout) {
                    Some((dir, branch)) => {
                        let wt = WorktreeRef {
                            name: plan.name.clone(),
                            branch,
                            cwd: Some(dir.clone()),
                        };
                        (dir, Some(wt))
                    }
                    None => {
                        return fail_agent(
                            format!("could not parse worktree add output: {}", stdout.trim()),
                            AgentFailureKind::Error,
                            None,
                            None,
                            0,
                            None,
                            None,
                            None,
                            None,
                        );
                    }
                }
            }
            Ok(out) => {
                let stderr = String::from_utf8_lossy(&out.stderr);
                return fail_agent(
                    format!(
                        "create worktree {} failed (exit {:?}): {}",
                        plan.name,
                        out.code,
                        stderr.trim()
                    ),
                    AgentFailureKind::Error,
                    None,
                    None,
                    0,
                    None,
                    None,
                    None,
                    None,
                );
            }
            Err(e) => {
                return fail_agent(
                    format!("create worktree {}: {e}", plan.name),
                    AgentFailureKind::Error,
                    None,
                    None,
                    0,
                    None,
                    None,
                    None,
                    None,
                );
            }
        }
    } else if let Some(inherited) = &task.inherited_worktree {
        let dir = inherited.cwd.clone().unwrap_or_else(|| config.cwd.clone());
        (dir, Some(inherited.clone()))
    } else {
        (config.cwd.clone(), None)
    };

    // 2. Build ACC LaunchRequest.
    let session_id = new_session_id(&task.step_id);
    let client_tag = "acc-flow";
    let req = LaunchRequest {
        harness: Some(task.harness),
        cwd: step_cwd.clone(),
        model: task.model.clone(),
        permission: task.permission.clone(),
        agent: task.agent.clone(),
        title: Some(format!("flow:{}", task.instance_id)),
        prompt: Some(task.prompt.clone()),
        attachments: task.attachments.clone(),
        labels: task.labels.clone(),
        launcher: task.launcher.clone(),
        worktree: worktree_ref.as_ref().map(|w| w.name.clone()),
        sandbox: task.sandbox.clone(),
        require_sandbox: task.require_sandbox,
        system_prompt: task.system_prompt.clone(),
        ask_for_plan: task.ask_for_plan,
        spend_cap: task.spend_cap,
        account: task.account.clone(),
        ..LaunchRequest::default()
    };

    let mut recorder = if config.record_wire {
        artifact_dir.as_ref().and_then(|dir| {
            let rec_dir = if task.artifact_dir.is_some() {
                dir.join("acc")
            } else {
                dir.clone()
            };
            StepRecorder::create(rec_dir).ok()
        })
    } else {
        None
    };

    // 3. Launch detached session through acc-core + acc-ssh.
    let (mut session, launch_exec) = match Session::launch(req, &session_id, client_tag, now_ms()) {
        Ok(pair) => pair,
        Err(e) => {
            return fail_agent(
                format!("launch request rejected: {e}"),
                AgentFailureKind::Error,
                None,
                None,
                0,
                worktree_ref,
                None,
                None,
                None,
            );
        }
    };

    if let Some(pol) = task.policy.clone() {
        let updates = session.set_policy(Some(pol));
        if let Some(rec) = recorder.as_mut() {
            rec.record_updates(&updates);
        }
    }

    let launch_out = match host.exec(&launch_exec.script, &launch_exec.stdin).await {
        Ok(o) => o,
        Err(e) => {
            return fail_agent(
                format!("launch on host: {e}"),
                AgentFailureKind::Error,
                Some(session_id),
                None,
                0,
                worktree_ref,
                None,
                None,
                None,
            );
        }
    };
    if launch_out.code == Some(EXIT_NO_SANDBOX) {
        let stdout = launch_out.stdout_str();
        let reason = match parse_sandbox(&stdout) {
            Some(Applied::None { reason }) => reason,
            _ => String::from_utf8_lossy(&launch_out.stderr).trim().to_owned(),
        };
        return fail_agent(
            format!("sandbox required but unavailable: {reason}"),
            AgentFailureKind::Error,
            Some(session_id),
            None,
            0,
            worktree_ref,
            None,
            None,
            None,
        );
    }
    let launch_out = match launch_out.ok() {
        Ok(o) => o,
        Err(e) => {
            return fail_agent(
                format!("launch on host: {e}"),
                AgentFailureKind::Error,
                Some(session_id),
                None,
                0,
                worktree_ref,
                None,
                None,
                None,
            );
        }
    };

    let init_updates = session.on_launched(&launch_out.stdout_str());
    if let Some(rec) = recorder.as_mut() {
        rec.write_spec(session.spec());
        rec.record_updates(&init_updates);
    }

    if let Err(e) = flush_transmit(&host, &mut session, &mut recorder).await {
        return fail_agent(
            e,
            AgentFailureKind::Error,
            Some(session_id),
            None,
            0,
            worktree_ref,
            None,
            None,
            None,
        );
    }

    let pipe = match Detached::attach(host.clone(), &session_id, session.offset()) {
        Ok(p) => p,
        Err(e) => {
            return fail_agent(
                format!("attach detached log: {e}"),
                AgentFailureKind::Error,
                Some(session_id),
                None,
                0,
                worktree_ref,
                None,
                None,
                None,
            );
        }
    };

    // 4. Drive event loop until TurnCompleted, Auth/Error, Exit, or Timeout.
    let timeout_secs = task.timeout_secs.unwrap_or(config.default_timeout_secs);
    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let mut saw_turn_completed = false;
    let mut fatal_error: Option<String> = None;
    let mut failure_kind = AgentFailureKind::Error;
    let mut started_model: Option<String> = None;
    let mut exited = false;

    loop {
        let now = Instant::now();
        if now >= deadline {
            fatal_error = Some(format!("timed out after {timeout_secs}s"));
            failure_kind = AgentFailureKind::TimedOut;
            break;
        }
        let rem = deadline.saturating_duration_since(now);
        let tick_wait = session
            .next_tick_ms()
            .map(|at| Duration::from_millis(at.saturating_sub(now_ms())));

        let (wait, is_tick) = match tick_wait {
            Some(t) if t <= rem => (t, true),
            _ => (rem, false),
        };

        let read = match tokio::time::timeout(wait, pipe.read()).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                fatal_error = Some(format!("read session log: {e}"));
                break;
            }
            Err(_) => {
                if is_tick {
                    let updates = session.tick(now_ms());
                    if let Some(rec) = recorder.as_mut() {
                        rec.record_updates(&updates);
                    }
                    let _ = flush_transmit(&host, &mut session, &mut recorder).await;
                    if check_updates(
                        &updates,
                        &mut saw_turn_completed,
                        &mut fatal_error,
                        &mut failure_kind,
                        &mut started_model,
                    ) {
                        break;
                    }
                    continue;
                }
                fatal_error = Some(format!("timed out after {timeout_secs}s"));
                failure_kind = AgentFailureKind::TimedOut;
                break;
            }
        };

        match read {
            Read::Data(bytes) => {
                if let Some(rec) = recorder.as_mut() {
                    rec.record_out(&bytes);
                }
                let updates = session.feed(&bytes, now_ms());
                if let Some(rec) = recorder.as_mut() {
                    rec.record_updates(&updates);
                }
                if let Err(e) = flush_transmit(&host, &mut session, &mut recorder).await {
                    fatal_error = Some(e);
                    break;
                }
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
            Read::Exited(code) => {
                exited = true;
                let exit_text = code.map_or_else(String::new, |c| c.to_string());
                let updates = session.on_exit_file(&exit_text, now_ms());
                if let Some(rec) = recorder.as_mut() {
                    rec.record_updates(&updates);
                }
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
        }
    }

    if let Some(rec) = recorder.as_ref() {
        let stderr_text = read_session_stderr(&host, &session_id).await;
        rec.write_stderr(&stderr_text);
        rec.write_spec(session.spec());
        rec.write_transcript(&session);
    }

    let resolved_model = session
        .options()
        .iter()
        .find(|o| o.id == OptionId::Model)
        .and_then(|o| o.current.clone())
        .or(started_model)
        .or_else(|| session.spec().model.clone());
    let turns = session
        .transcript()
        .items()
        .iter()
        .filter(|i| i.kind == ItemKind::AgentMessage)
        .count();
    let text = extract_assistant_text(&session);
    let usage = non_empty_usage(session.usage());

    if !exited {
        let kill = session.kill_exec();
        let _ = host.exec(&kill.script, &kill.stdin).await;
    }
    if !config.keep_sessions {
        let rm = session.remove_exec();
        let _ = host.exec(&rm.script, &rm.stdin).await;
    }

    // 5. Capture unified git diff when running in an isolated worktree
    // (even on timeout, partial edits may exist).
    let diff = if let Some(wt) = worktree_ref.as_ref() {
        capture_worktree_diff(&host, &wt.name, artifact_dir.as_deref()).await
    } else {
        None
    };

    // 6. Run optional post-step verification command (skip when auth-blocked).
    let verify = if let Some(verify_cmd) = &task.verify
        && failure_kind != AgentFailureKind::AuthRequired
        && (fatal_error.is_none() || !task.verify_fatal)
    {
        let verify_timeout = task.verify_timeout_secs.unwrap_or(timeout_secs);
        Some(
            run_verifier(
                &host,
                &step_cwd,
                verify_cmd,
                verify_timeout,
                artifact_dir.as_deref(),
                &task.step_id,
                worktree_ref.as_ref().map(|w| w.name.as_str()),
                &task.verify_env,
            )
            .await,
        )
    } else {
        None
    };

    if let Some(err) = fatal_error {
        return fail_agent(
            err,
            failure_kind,
            Some(session_id),
            resolved_model,
            turns,
            worktree_ref,
            diff,
            verify,
            usage,
        );
    }

    if task.verify_fatal
        && let Some(vr) = &verify
        && !vr.passed
    {
        let detail = vr.summary.as_deref().unwrap_or("verify failed");
        let err = if vr.timed_out {
            format!("verify command `{}` timed out", vr.command)
        } else {
            format!(
                "verify command `{}` failed (exit {:?}): {detail}",
                vr.command, vr.exit_code
            )
        };
        return fail_agent(
            err,
            AgentFailureKind::VerifyFailed,
            Some(session_id),
            resolved_model,
            turns,
            worktree_ref,
            diff,
            verify,
            usage,
        );
    }

    TaskOutcome::AgentCompleted {
        text,
        session_id: Some(session_id),
        resolved_model,
        turns,
        worktree: worktree_ref,
        diff,
        verify,
        usage,
    }
}

#[allow(clippy::too_many_arguments)]
fn fail_agent(
    error: String,
    kind: AgentFailureKind,
    session_id: Option<String>,
    resolved_model: Option<String>,
    turns: usize,
    worktree: Option<WorktreeRef>,
    diff: Option<DiffStats>,
    verify: Option<VerifyReport>,
    usage: Option<Usage>,
) -> TaskOutcome {
    TaskOutcome::AgentFailed {
        error,
        kind,
        session_id,
        resolved_model,
        turns,
        worktree,
        diff,
        verify,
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

#[allow(clippy::too_many_arguments)]
async fn run_verifier(
    host: &Host,
    cwd: &str,
    cmd: &str,
    timeout_secs: u64,
    artifact_dir: Option<&Path>,
    step_id: &str,
    worktree: Option<&str>,
    extra_env: &BTreeMap<String, String>,
) -> VerifyReport {
    let mut script = format!(
        "cd {} || exit 2\nexport ACC_FLOW_STEP={}\nexport ACC_FLOW_WORKTREE={}\n",
        quote(cwd),
        quote(step_id),
        quote(worktree.unwrap_or("")),
    );
    if let Some(dir) = artifact_dir {
        script.push_str(&format!(
            "export ACC_FLOW_OUT={}\n",
            quote(&dir.to_string_lossy())
        ));
    }
    for (k, v) in extra_env {
        if !k.is_empty() && k.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            script.push_str(&format!("export {k}={}\n", quote(v)));
        }
    }
    script.push_str(cmd);
    script.push('\n');

    let start = Instant::now();
    let res = tokio::time::timeout(Duration::from_secs(timeout_secs), host.exec(&script, b"")).await;
    let duration_ms = elapsed_ms(start);

    let write_logs = |stdout: &[u8], stderr: &[u8]| -> (Option<String>, Option<String>) {
        let Some(dir) = artifact_dir else {
            return (None, None);
        };
        let out_p = dir.join("verify.stdout.log");
        let err_p = dir.join("verify.stderr.log");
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
            let passed = out.code == Some(0);
            let summary = if passed {
                None
            } else {
                let stderr = String::from_utf8_lossy(&out.stderr);
                let stdout = out.stdout_str();
                let detail = if stderr.trim().is_empty() {
                    stdout.trim()
                } else {
                    stderr.trim()
                };
                Some(clip_tail(detail, 2000))
            };
            VerifyReport {
                command: cmd.to_owned(),
                passed,
                exit_code: out.code.and_then(|c| i32::try_from(c).ok()),
                timed_out: false,
                duration_ms,
                stdout_path,
                stderr_path,
                summary,
            }
        }
        Ok(Err(e)) => {
            let msg = e.to_string();
            let (stdout_path, stderr_path) = write_logs(b"", msg.as_bytes());
            VerifyReport {
                command: cmd.to_owned(),
                passed: false,
                exit_code: None,
                timed_out: false,
                duration_ms,
                stdout_path,
                stderr_path,
                summary: Some(msg),
            }
        }
        Err(_) => {
            let msg = format!("verifier timed out after {timeout_secs}s\n");
            let (stdout_path, stderr_path) = write_logs(b"", msg.as_bytes());
            VerifyReport {
                command: cmd.to_owned(),
                passed: false,
                exit_code: Some(124),
                timed_out: true,
                duration_ms,
                stdout_path,
                stderr_path,
                summary: Some(msg.trim().to_owned()),
            }
        }
    }
}

async fn read_session_stderr(host: &Host, session_id: &str) -> String {
    let Some(dir) = SessionDir::new(session_id) else {
        return String::new();
    };
    let err_path = format!("\"$HOME\"/{}/{}/err", acc_core::detached::ROOT, dir.id());
    let script = format!("f={err_path}; [ -f \"$f\" ] && cat \"$f\"; true\n");
    host.exec(&script, b"")
        .await
        .ok()
        .map(|o| o.stdout_str())
        .unwrap_or_default()
}

async fn execute_shell_task(host: Arc<Host>, config: Arc<RunnerConfig>, task: ShellTask) -> TaskOutcome {
    let dir = task
        .worktree
        .as_ref()
        .and_then(|w| w.cwd.as_deref())
        .unwrap_or(&config.cwd);
    let script = format!("cd {} && {}\n", quote(dir), task.command);
    let timeout = Duration::from_secs(task.timeout_secs.unwrap_or(config.default_timeout_secs));
    match tokio::time::timeout(timeout, host.exec(&script, b"")).await {
        Ok(Ok(out)) => TaskOutcome::ShellCompleted {
            stdout: out.stdout_str(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
            exit_code: out.code.and_then(|c| i32::try_from(c).ok()).unwrap_or(1),
        },
        Ok(Err(e)) => TaskOutcome::ShellCompleted {
            stdout: String::new(),
            stderr: e.to_string(),
            exit_code: 1,
        },
        Err(_) => TaskOutcome::ShellCompleted {
            stdout: String::new(),
            stderr: format!("shell command timed out after {}s", timeout.as_secs()),
            exit_code: 124,
        },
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

async fn flush_transmit(
    host: &Host,
    session: &mut Session,
    recorder: &mut Option<StepRecorder>,
) -> std::result::Result<(), String> {
    let tx = session.take_transmit();
    if !tx.is_empty() {
        if let Some(rec) = recorder.as_mut() {
            rec.record_in(&tx);
        }
        let exec = session.input_exec(tx);
        let out = host
            .exec(&exec.script, &exec.stdin)
            .await
            .map_err(|e| format!("write to harness: {e}"))?;
        if out.code != Some(EXIT_NOT_RUNNING) {
            out.ok().map_err(|e| format!("write to harness: {e}"))?;
        }
    }
    if let Some(spec_exec) = session.take_spec_write() {
        if let Some(rec) = recorder.as_ref() {
            rec.write_spec(session.spec());
        }
        let _ = host.exec(&spec_exec.script, &spec_exec.stdin).await;
    }
    Ok(())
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

fn action_step_id(action: &Action) -> &str {
    match action {
        Action::RunAgent(t) => &t.step_id,
        Action::RunShell(t) => &t.step_id,
        Action::MergeWorktrees(t) => &t.step_id,
        Action::AwaitGate(t) => &t.step_id,
    }
}

fn describe_action(action: &Action) -> (&'static str, String) {
    match action {
        Action::RunAgent(t) => {
            let model = t.model.as_deref().map(|m| format!(":{m}")).unwrap_or_default();
            (
                "agent",
                format!("{}{model} (attempt {})", t.harness.display_name(), t.attempt),
            )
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
        TaskOutcome::AgentCompleted { .. } => (true, None, None),
        TaskOutcome::AgentFailed { error, kind, .. } => (false, Some(*kind), Some(error.clone())),
        TaskOutcome::ShellCompleted {
            exit_code, stderr, ..
        } => {
            if *exit_code == 0 {
                (true, None, None)
            } else {
                (false, None, Some(format!("exit {exit_code}: {}", stderr.trim())))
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

fn build_report(engine: &FlowEngine, config: &RunnerConfig, started: Instant) -> FlowRunReport {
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
        wall_ms: elapsed_ms(started),
        total_cost_usd,
        total_input_tokens,
        total_output_tokens,
        output: engine.output().cloned(),
        traces,
        snapshot: engine.snapshot(),
    }
}

fn persist_report(engine: &FlowEngine, config: &RunnerConfig, started: Instant) {
    if config.write_report
        && let Some(dir) = &config.out_dir
    {
        let report = build_report(engine, config, started);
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

/// Optional per-step wire traffic recorder.
#[derive(Debug)]
struct StepRecorder {
    dir: PathBuf,
    in_file: File,
    out_file: File,
    events_file: File,
    unrecognized_file: File,
}

impl StepRecorder {
    fn create(dir: PathBuf) -> std::io::Result<Self> {
        fs::create_dir_all(&dir)?;
        let open = |name: &str| {
            OpenOptions::new()
                .create(true)
                .truncate(true)
                .write(true)
                .open(dir.join(name))
        };
        Ok(Self {
            in_file: open("in.ndjson")?,
            out_file: open("out.ndjson")?,
            events_file: open("events.ndjson")?,
            unrecognized_file: open("unrecognized.ndjson")?,
            dir,
        })
    }

    fn record_in(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            let _ = self.in_file.write_all(bytes);
            let _ = self.in_file.flush();
        }
    }

    fn record_out(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            let _ = self.out_file.write_all(bytes);
            let _ = self.out_file.flush();
        }
    }

    fn record_updates(&mut self, updates: &[Update]) {
        for u in updates {
            if let Ok(line) = serde_json::to_string(&u.event) {
                let _ = writeln!(self.events_file, "{line}");
                if matches!(u.event, Event::Unrecognized { .. }) {
                    let _ = writeln!(self.unrecognized_file, "{line}");
                }
            }
        }
        let _ = self.events_file.flush();
        let _ = self.unrecognized_file.flush();
    }

    fn write_spec(&self, spec: &acc_core::session::SessionSpec) {
        if let Ok(pretty) = serde_json::to_string_pretty(spec) {
            let _ = fs::write(self.dir.join("spec.json"), pretty);
        }
    }

    fn write_transcript(&self, session: &Session) {
        if let Ok(pretty) = serde_json::to_string_pretty(session.transcript()) {
            let _ = fs::write(self.dir.join("transcript.json"), pretty);
        }
    }

    fn write_stderr(&self, text: &str) {
        let _ = fs::write(self.dir.join("err.txt"), text);
    }
}
