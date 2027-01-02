//! Task outcome completion and output extraction for [`crate::FlowEngine`].

use serde_json::{Value, json};

use crate::error::FlowError;
use crate::extract::extract_json;
use crate::spec::{ConflictPolicy, OutputFormat};

use super::super::types::{AgentFailureKind, ExecKind, ExecNode, NodeOutput, NodeStatus, TaskOutcome};
use super::stamp_timing;

pub(in crate::engine) fn complete_node(
    node: &mut ExecNode,
    task_id: &str,
    outcome: &TaskOutcome,
    now_ms: Option<u64>,
) -> bool {
    let handled = complete_node_inner(node, task_id, outcome, now_ms);
    if handled {
        stamp_timing(node, now_ms);
    }
    handled
}

fn complete_node_inner(
    node: &mut ExecNode,
    task_id: &str,
    outcome: &TaskOutcome,
    now_ms: Option<u64>,
) -> bool {
    match &mut node.kind {
        ExecKind::Agent {
            spec,
            failure_kind,
            active_task_id,
        } => {
            if active_task_id.as_deref() != Some(task_id) {
                return false;
            }
            *active_task_id = None;
            match outcome {
                TaskOutcome::AgentCompleted {
                    text,
                    session_id,
                    resolved_model,
                    turns,
                    duration_ms,
                    usage,
                } => {
                    let parsed_json = match spec.output {
                        OutputFormat::Text => None,
                        OutputFormat::Json => match extract_json(text) {
                            Ok(v) => Some(v),
                            Err(msg) => {
                                let err = FlowError::InvalidJsonOutput {
                                    step_id: node.logical_id.clone(),
                                    message: msg,
                                }
                                .to_string();
                                *failure_kind = Some(AgentFailureKind::Error);
                                node.output = Some(NodeOutput {
                                    text: text.clone(),
                                    worktree: node.inherited_worktree.clone(),
                                    session_id: session_id.clone(),
                                    resolved_model: resolved_model.clone(),
                                    turns: *turns,
                                    duration_ms: *duration_ms,
                                    usage: usage.clone(),
                                    ..NodeOutput::default()
                                });
                                node.status = NodeStatus::Failed { error: err };
                                return true;
                            }
                        },
                    };
                    *failure_kind = None;
                    node.output = Some(NodeOutput {
                        text: text.clone(),
                        json: parsed_json,
                        worktree: node.inherited_worktree.clone(),
                        exit_code: Some(0),
                        session_id: session_id.clone(),
                        resolved_model: resolved_model.clone(),
                        turns: *turns,
                        duration_ms: *duration_ms,
                        usage: usage.clone(),
                        ..NodeOutput::default()
                    });
                    node.status = NodeStatus::Completed;
                    true
                }
                TaskOutcome::AgentFailed {
                    error,
                    kind,
                    session_id,
                    resolved_model,
                    turns,
                    duration_ms,
                    usage,
                } => {
                    *failure_kind = Some(*kind);
                    node.output = Some(NodeOutput {
                        worktree: node.inherited_worktree.clone(),
                        session_id: session_id.clone(),
                        resolved_model: resolved_model.clone(),
                        turns: *turns,
                        duration_ms: *duration_ms,
                        usage: usage.clone(),
                        ..NodeOutput::default()
                    });
                    node.status = NodeStatus::Failed { error: error.clone() };
                    true
                }
                _ => {
                    *failure_kind = Some(AgentFailureKind::Error);
                    node.status = NodeStatus::Failed {
                        error: "mismatched task outcome for agent task".to_owned(),
                    };
                    true
                }
            }
        }

        ExecKind::Shell { spec, active_task_id } => {
            if active_task_id.as_deref() != Some(task_id) {
                return false;
            }
            *active_task_id = None;
            match outcome {
                TaskOutcome::ShellCompleted {
                    stdout,
                    stderr,
                    exit_code,
                    timed_out,
                    duration_ms,
                    stdout_path,
                    stderr_path,
                } => {
                    let ok_code = *exit_code == Some(0) && !*timed_out;
                    let base_out = NodeOutput {
                        text: stdout.clone(),
                        worktree: node.inherited_worktree.clone(),
                        exit_code: *exit_code,
                        timed_out: *timed_out,
                        duration_ms: *duration_ms,
                        stdout_path: stdout_path.clone(),
                        stderr_path: stderr_path.clone(),
                        ..NodeOutput::default()
                    };
                    if !ok_code && !spec.allow_failure {
                        let detail = if stderr.trim().is_empty() {
                            stdout.trim()
                        } else {
                            stderr.trim()
                        };
                        let err = if *timed_out {
                            format!("shell timed out: {detail}")
                        } else {
                            format!("shell exited {:?}: {detail}", exit_code)
                        };
                        node.output = Some(base_out);
                        node.status = NodeStatus::Failed { error: err };
                        return true;
                    }
                    let parsed_json = match spec.output {
                        OutputFormat::Text => None,
                        OutputFormat::Json => match extract_json(stdout) {
                            Ok(v) => Some(v),
                            Err(msg) => {
                                node.output = Some(base_out);
                                node.status = NodeStatus::Failed {
                                    error: FlowError::InvalidJsonOutput {
                                        step_id: node.logical_id.clone(),
                                        message: msg,
                                    }
                                    .to_string(),
                                };
                                return true;
                            }
                        },
                    };
                    let mut out = base_out;
                    out.json = parsed_json;
                    node.output = Some(out);
                    node.status = NodeStatus::Completed;
                    true
                }
                _ => {
                    node.status = NodeStatus::Failed {
                        error: "mismatched task outcome for shell task".to_owned(),
                    };
                    true
                }
            }
        }

        ExecKind::Worktree {
            worktree,
            active_prepare_task_id,
            active_diff_task_id,
            diff_done,
            diff,
            child,
            ..
        } => {
            if active_prepare_task_id.as_deref() == Some(task_id) {
                *active_prepare_task_id = None;
                match outcome {
                    TaskOutcome::WorktreePrepared { worktree: wt } => {
                        *worktree = Some(wt.clone());
                    }
                    TaskOutcome::WorktreeFailed { error } => {
                        node.status = NodeStatus::Failed { error: error.clone() };
                    }
                    _ => {
                        node.status = NodeStatus::Failed {
                            error: "mismatched task outcome for worktree prepare".to_owned(),
                        };
                    }
                }
                return true;
            }
            if active_diff_task_id.as_deref() == Some(task_id) {
                *active_diff_task_id = None;
                *diff_done = true;
                if let TaskOutcome::DiffCaptured { diff: d } = outcome {
                    *diff = d.clone();
                }
                return true;
            }
            complete_node(child, task_id, outcome, now_ms)
        }

        ExecKind::Retry { child, .. } => complete_node(child, task_id, outcome, now_ms),

        ExecKind::Merge {
            spec,
            child,
            active_merge_task_id,
        } => {
            if active_merge_task_id.as_deref() == Some(task_id) {
                *active_merge_task_id = None;
                return match outcome {
                    TaskOutcome::MergeCompleted {
                        merged,
                        skipped,
                        error,
                    } => {
                        if let Some(err) = error
                            && spec.on_conflict == ConflictPolicy::Fail
                        {
                            node.status = NodeStatus::Failed {
                                error: format!("worktree merge failed: {err}"),
                            };
                            return true;
                        }
                        let mut out = child.output.clone().unwrap_or_default();
                        if let Some(Value::Object(ref mut obj)) = out.json {
                            obj.insert(
                                "_merge".to_owned(),
                                json!({ "merged": merged, "skipped": skipped }),
                            );
                        }
                        node.output = Some(out);
                        node.status = NodeStatus::Completed;
                        true
                    }
                    _ => {
                        node.status = NodeStatus::Failed {
                            error: "mismatched task outcome for merge task".to_owned(),
                        };
                        true
                    }
                };
            }
            complete_node(child, task_id, outcome, now_ms)
        }

        ExecKind::Gate { active_task_id, .. } => {
            if active_task_id.as_deref() != Some(task_id) {
                return false;
            }
            *active_task_id = None;
            match outcome {
                TaskOutcome::GateResolved { approved, feedback } => {
                    if *approved {
                        let text = feedback.clone().unwrap_or_else(|| "approved".to_owned());
                        node.output = Some(NodeOutput {
                            text,
                            json: Some(json!({
                                "approved": true,
                                "feedback": feedback,
                            })),
                            worktree: node.inherited_worktree.clone(),
                            ..NodeOutput::default()
                        });
                        node.status = NodeStatus::Completed;
                    } else {
                        let reason = feedback.clone().unwrap_or_else(|| "rejected at gate".to_owned());
                        node.status = NodeStatus::Failed { error: reason };
                    }
                    true
                }
                _ => {
                    node.status = NodeStatus::Failed {
                        error: "mismatched task outcome for gate task".to_owned(),
                    };
                    true
                }
            }
        }

        ExecKind::Sequence { children, .. }
        | ExecKind::Parallel { children, .. }
        | ExecKind::Map { children, .. } => {
            for child in children.iter_mut() {
                if complete_node(child, task_id, outcome, now_ms) {
                    return true;
                }
            }
            false
        }
    }
}
