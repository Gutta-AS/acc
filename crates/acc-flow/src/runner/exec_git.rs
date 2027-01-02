//! Git worktree task executors: creation, unified diff capture, and merging.

use std::fs;
use std::path::Path;
use std::sync::Arc;

use acc_core::item::parse_unified;
use acc_core::worktree::{self, EXIT_CONFLICT};
use acc_ssh::Host;

use crate::engine::{DiffStats, DiffTask, MergeTask, TaskOutcome, WorktreeRef, WorktreeTask};
use crate::spec::{ConflictPolicy, MergeStrategy};

use super::{RunnerConfig, RunnerEvent, now_ms, resolve_artifact_dir};

pub(super) async fn execute_worktree_task(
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

pub(super) async fn execute_diff_task(
    host: Arc<Host>,
    config: Arc<RunnerConfig>,
    task: DiffTask,
) -> TaskOutcome {
    let (artifact_dir, _) = resolve_artifact_dir(&config, &task.step_id, &task.task_id);
    if let Some(dir) = &artifact_dir {
        let _ = fs::create_dir_all(dir);
    }
    let diff = capture_worktree_diff(&host, &task.worktree.name, artifact_dir.as_deref()).await;
    TaskOutcome::DiffCaptured { diff }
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

pub(super) async fn execute_merge_task(host: Arc<Host>, task: MergeTask) -> (TaskOutcome, Vec<RunnerEvent>) {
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
