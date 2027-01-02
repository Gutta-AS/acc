//! POSIX shell step executor with timeout enforcement and stdout/stderr artifact logging.

use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant};

use acc_core::shell::quote;
use acc_ssh::Host;

use crate::engine::{ShellTask, TaskOutcome};

use super::{RunnerConfig, elapsed_ms, resolve_artifact_dir};

pub(super) async fn execute_shell_task(
    host: Arc<Host>,
    config: Arc<RunnerConfig>,
    task: ShellTask,
) -> TaskOutcome {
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

pub(super) fn clip_tail(s: &str, max_chars: usize) -> String {
    let total = s.chars().count();
    if total <= max_chars {
        s.to_owned()
    } else {
        let skip = total.saturating_sub(max_chars);
        let tail: String = s.chars().skip(skip).collect();
        format!("…{tail}")
    }
}
