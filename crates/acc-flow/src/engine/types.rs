//! Public data, action, outcome, trace, and snapshot types for [`crate::FlowEngine`].

use std::collections::{BTreeMap, HashSet};

use acc_core::Harness;
use acc_core::command::Attachment;
use acc_core::event::Usage;
use acc_core::harness::Launcher;
use acc_core::policy::Policy;
use acc_core::sandbox::Sandbox;
use acc_core::session::SpendCap;
use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value};

use crate::spec::{
    AgentSpec, ConflictPolicy, GateSpec, MapSpec, MergeSpec, MergeStrategy, OutputFormat, RetrySpec,
    ShellSpec, Workflow, WorktreeSpec,
};

/// Version of [`FlowSnapshot`].
pub const SNAPSHOT_VERSION: u32 = 3;

/// High-level workflow status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlowStatus {
    Running,
    WaitingForGate,
    Completed,
    Failed,
}

/// Lifecycle state of a single node instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum NodeStatus {
    Pending,
    Running,
    WaitingGate,
    Merging,
    Completed,
    Failed { error: String },
    Skipped,
}

impl NodeStatus {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self,
            NodeStatus::Completed | NodeStatus::Failed { .. } | NodeStatus::Skipped
        )
    }

    pub fn is_active(&self) -> bool {
        matches!(
            self,
            NodeStatus::Running | NodeStatus::WaitingGate | NodeStatus::Merging
        )
    }
}

/// Classification of an agent step failure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentFailureKind {
    AuthRequired,
    TimedOut,
    #[default]
    Error,
}

/// A git worktree allocated for a [`crate::Node::Worktree`] block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeRef {
    /// ACC worktree name under `~/.acc/w/<name>`.
    pub name: String,
    /// Git branch checked out in the worktree.
    pub branch: String,
    /// Absolute directory on the host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
}

/// Summary of git changes captured from a [`crate::Node::Worktree`] block.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffStats {
    pub files: usize,
    pub added: usize,
    pub removed: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Standardized output produced by every [`crate::Node`] brick.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeOutput {
    /// Text output (agent response, shell stdout, or composite summary).
    pub text: String,
    /// Structured JSON output (from `OutputFormat::Json` or composite aggregation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json: Option<Value>,
    /// Isolated worktree owned or inherited by this node, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<WorktreeRef>,
    /// Isolated worktrees collected across child nodes (`Parallel`, `Map`, `Sequence`),
    /// consumed by any enclosing [`crate::Node::Merge`] brick.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub worktrees: Vec<WorktreeRef>,
    /// Unified diff stats captured by a [`crate::Node::Worktree`] block, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<DiffStats>,
    /// Exit code (for shell steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Whether the step timed out (for shell steps).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub timed_out: bool,
    /// Wall-clock duration in milliseconds (populated by runner).
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub duration_ms: u64,
    /// Optional path where stdout was saved (for shell steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stdout_path: Option<String>,
    /// Optional path where stderr was saved (for shell steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stderr_path: Option<String>,
    /// ACC session id (for agent steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Resolved model name reported by the harness (for agent steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_model: Option<String>,
    /// Assistant turn count (for agent steps).
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub turns: usize,
    /// Harness-reported usage (for agent steps).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

fn is_zero_usize(n: &usize) -> bool {
    *n == 0
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

impl NodeOutput {
    /// Returns every unique worktree associated with this output (both
    /// aggregated `worktrees` and direct `worktree`).
    pub fn all_worktrees(&self) -> Vec<WorktreeRef> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for wt in &self.worktrees {
            if seen.insert(wt.name.clone()) {
                out.push(wt.clone());
            }
        }
        if let Some(wt) = &self.worktree
            && seen.insert(wt.name.clone())
        {
            out.push(wt.clone());
        }
        out
    }

    /// Converts this output into a JSON context object accessible via
    /// `{{steps.<id>.text}}`, `{{steps.<id>.json}}`, `{{steps.<id>.branch}}`, etc.
    pub fn to_context_value(&self) -> Value {
        let mut map = JsonMap::new();
        map.insert("text".to_owned(), Value::String(self.text.clone()));
        if let Some(j) = &self.json {
            map.insert("json".to_owned(), j.clone());
        }
        if let Some(wt) = &self.worktree {
            map.insert("worktree".to_owned(), Value::String(wt.name.clone()));
            map.insert("branch".to_owned(), Value::String(wt.branch.clone()));
            if let Some(cwd) = &wt.cwd {
                map.insert("cwd".to_owned(), Value::String(cwd.clone()));
            }
        }
        if let Some(diff) = &self.diff
            && let Ok(v) = serde_json::to_value(diff)
        {
            map.insert("diff".to_owned(), v);
        }
        if let Some(code) = self.exit_code {
            map.insert("exit_code".to_owned(), Value::from(code));
        }
        if let Some(sid) = &self.session_id {
            map.insert("session_id".to_owned(), Value::String(sid.clone()));
        }
        Value::Object(map)
    }
}

/// An executable action emitted by [`crate::FlowEngine::poll`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    /// Create (or reuse) an isolated git worktree for a [`crate::Node::Worktree`] block.
    PrepareWorktree(WorktreeTask),
    /// Capture unified git diff stats for a [`crate::Node::Worktree`] block.
    CaptureDiff(DiffTask),
    /// Launch and run an ACC agent session.
    RunAgent(Box<AgentTask>),
    /// Execute a POSIX shell command on the target host.
    RunShell(ShellTask),
    /// Merge isolated worktrees collected by a [`crate::Node::Merge`] block.
    MergeWorktrees(MergeTask),
    /// Pause for human/embedder approval at a `Gate` node.
    AwaitGate(GateTask),
}

impl Action {
    pub fn task_id(&self) -> &str {
        match self {
            Action::PrepareWorktree(t) => &t.task_id,
            Action::CaptureDiff(t) => &t.task_id,
            Action::RunAgent(t) => &t.task_id,
            Action::RunShell(t) => &t.task_id,
            Action::MergeWorktrees(t) => &t.task_id,
            Action::AwaitGate(t) => &t.task_id,
        }
    }

    pub fn instance_id(&self) -> &str {
        match self {
            Action::PrepareWorktree(t) => &t.instance_id,
            Action::CaptureDiff(t) => &t.instance_id,
            Action::RunAgent(t) => &t.instance_id,
            Action::RunShell(t) => &t.instance_id,
            Action::MergeWorktrees(t) => &t.instance_id,
            Action::AwaitGate(t) => &t.instance_id,
        }
    }

    pub fn step_id(&self) -> &str {
        match self {
            Action::PrepareWorktree(t) => &t.step_id,
            Action::CaptureDiff(t) => &t.step_id,
            Action::RunAgent(t) => &t.step_id,
            Action::RunShell(t) => &t.step_id,
            Action::MergeWorktrees(t) => &t.step_id,
            Action::AwaitGate(t) => &t.step_id,
        }
    }
}

/// Request to create (or reuse) an isolated git worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeTask {
    pub task_id: String,
    pub instance_id: String,
    pub step_id: String,
    pub name: String,
    pub base: Option<String>,
    pub branch: Option<String>,
    pub fetch: bool,
}

/// Request to capture a worktree's unified git diff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffTask {
    pub task_id: String,
    pub instance_id: String,
    pub step_id: String,
    pub worktree: WorktreeRef,
}

/// Fully rendered, ready-to-launch agent task (single responsibility: run agent).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentTask {
    pub task_id: String,
    pub instance_id: String,
    pub step_id: String,
    pub harness: Harness,
    pub model: Option<String>,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    pub system_prompt: Option<String>,
    pub permission: Option<String>,
    pub agent: Option<String>,
    pub account: Option<String>,
    pub launcher: Option<Launcher>,
    pub sandbox: Option<Sandbox>,
    pub require_sandbox: bool,
    pub policy: Option<Policy>,
    pub spend_cap: Option<SpendCap>,
    pub ask_for_plan: bool,
    pub output: OutputFormat,
    pub timeout_secs: Option<u64>,
    pub labels: BTreeMap<String, String>,
    /// Inherited worktree context from an enclosing [`crate::Node::Worktree`] or prior step.
    pub worktree: Option<WorktreeRef>,
}

/// Fully rendered host shell task.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellTask {
    pub task_id: String,
    pub instance_id: String,
    pub step_id: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    pub output: OutputFormat,
    pub timeout_secs: Option<u64>,
    pub allow_failure: bool,
    pub worktree: Option<WorktreeRef>,
}

/// Worktree integration task emitted by a [`crate::Node::Merge`] brick.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeTask {
    pub task_id: String,
    pub instance_id: String,
    pub step_id: String,
    pub worktrees: Vec<WorktreeRef>,
    pub strategy: MergeStrategy,
    pub on_conflict: ConflictPolicy,
}

/// Gate task awaiting human or embedder approval.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateTask {
    pub task_id: String,
    pub instance_id: String,
    pub step_id: String,
    pub prompt: String,
}

/// Result supplied back to [`crate::FlowEngine::complete`] for a dispatched [`Action`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TaskResult {
    pub task_id: String,
    pub outcome: TaskOutcome,
}

/// Outcome variants matching [`Action`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum TaskOutcome {
    /// Isolated git worktree was created (or reused).
    WorktreePrepared { worktree: WorktreeRef },
    /// Creating the isolated git worktree failed.
    WorktreeFailed { error: String },
    /// Unified diff stats captured for a worktree.
    DiffCaptured {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff: Option<DiffStats>,
    },
    /// Agent finished a turn.
    AgentCompleted {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolved_model: Option<String>,
        #[serde(default)]
        turns: usize,
        #[serde(default)]
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
    },
    /// Agent failed, timed out, or was auth-blocked.
    AgentFailed {
        error: String,
        #[serde(default)]
        kind: AgentFailureKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resolved_model: Option<String>,
        #[serde(default)]
        turns: usize,
        #[serde(default)]
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Usage>,
    },
    /// Shell step finished.
    ShellCompleted {
        stdout: String,
        stderr: String,
        exit_code: Option<i32>,
        #[serde(default)]
        timed_out: bool,
        #[serde(default)]
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stdout_path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stderr_path: Option<String>,
    },
    /// Worktree merge step finished.
    MergeCompleted {
        merged: Vec<String>,
        skipped: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    /// Gate was approved or rejected.
    GateResolved {
        approved: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        feedback: Option<String>,
    },
}

/// Summary record for inspecting any node in the workflow tree.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeTrace {
    pub instance_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_instance_id: Option<String>,
    pub logical_id: String,
    pub kind: String,
    pub status: NodeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<AgentFailureKind>,
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<NodeOutput>,
}

impl NodeTrace {
    /// Wall-clock duration of this node in milliseconds, derived from
    /// `started_at_ms` / `finished_at_ms` when present, falling back to the
    /// step output's reported `duration_ms`.
    pub fn duration_ms(&self) -> Option<u64> {
        if let (Some(start), Some(end)) = (self.started_at_ms, self.finished_at_ms) {
            return Some(end.saturating_sub(start));
        }
        self.output
            .as_ref()
            .and_then(|o| (o.duration_ms > 0).then_some(o.duration_ms))
    }
}

/// Serializable snapshot of a [`crate::FlowEngine`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlowSnapshot {
    pub version: u32,
    pub run_id: String,
    pub workflow: Workflow,
    pub inputs: BTreeMap<String, Value>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub trace_context: BTreeMap<String, String>,
    pub next_task_seq: u64,
    pub root: ExecNode,
}

/// Live execution tree node (serialized inside [`FlowSnapshot`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecNode {
    pub instance_id: String,
    pub logical_id: String,
    pub status: NodeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    /// Local template bindings inherited from enclosing `Map` / `Retry` nodes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub local_bindings: BTreeMap<String, Value>,
    /// Inherited worktree context from an enclosing [`crate::Node::Worktree`] or prior step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inherited_worktree: Option<WorktreeRef>,
    /// Step outputs visible in this node's enclosing scopes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inherited_steps: BTreeMap<String, NodeOutput>,
    /// Output of the immediate predecessor in the enclosing `Sequence`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_output: Option<NodeOutput>,
    /// Final (or partial) output of this node.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<NodeOutput>,
    pub kind: ExecKind,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "exec_kind", rename_all = "snake_case")]
pub enum ExecKind {
    Agent {
        spec: Box<AgentSpec>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failure_kind: Option<AgentFailureKind>,
        active_task_id: Option<String>,
    },
    Shell {
        spec: ShellSpec,
        active_task_id: Option<String>,
    },
    Worktree {
        spec: Box<WorktreeSpec>,
        worktree: Option<WorktreeRef>,
        active_prepare_task_id: Option<String>,
        active_diff_task_id: Option<String>,
        diff_done: bool,
        diff: Option<DiffStats>,
        child: Box<ExecNode>,
    },
    Retry {
        spec: Box<RetrySpec>,
        attempt: u32,
        last_error: Option<String>,
        child: Box<ExecNode>,
    },
    Merge {
        spec: Box<MergeSpec>,
        child: Box<ExecNode>,
        active_merge_task_id: Option<String>,
    },
    Gate {
        spec: GateSpec,
        active_task_id: Option<String>,
    },
    Sequence {
        children: Vec<ExecNode>,
        current: usize,
        local_steps: BTreeMap<String, NodeOutput>,
    },
    Parallel {
        children: Vec<ExecNode>,
        max_concurrency: Option<usize>,
        fail_fast: bool,
    },
    Map {
        spec: Box<MapSpec>,
        expanded: bool,
        children: Vec<ExecNode>,
    },
}
