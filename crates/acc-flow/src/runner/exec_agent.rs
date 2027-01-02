//! Agent step executor on top of [`acc_ssh::ManagedSession`] and [`acc_ssh::WireRecorder`].

use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use acc_core::Event;
use acc_core::command::OptionId;
use acc_core::event::{ItemKind, Usage};
use acc_core::session::{LaunchRequest, Session, Update};
use acc_core::state::{BlockKind, RunState};
use acc_ssh::{Host, ManagedSession, PollResult, WireRecorder};
use tokio::sync::mpsc;

use crate::engine::{AgentFailureKind, AgentTask, TaskOutcome};

use super::{RunnerConfig, RunnerEvent, elapsed_ms, now_ms, resolve_artifact_dir};

static SESSION_SEQ: AtomicU64 = AtomicU64::new(1);

pub(super) async fn execute_agent_task(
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
