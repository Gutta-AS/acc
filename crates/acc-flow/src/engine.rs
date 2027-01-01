//! Sans-IO composable workflow state machine.
//!
//! [`FlowEngine`] owns zero sockets, processes, or async runtimes. Every node
//! in the recursive [`Node`] tree does one job and yields a [`NodeOutput`]:
//!
//! 1. Call [`FlowEngine::poll`] to obtain all ready [`Action`]s respecting
//!    sequence order, data dependencies, and `Parallel`/`Map` concurrency caps.
//! 2. Execute each action (prepare a worktree, run an ACC agent, run a shell
//!    command, capture a worktree diff, merge worktrees, or ask at a gate).
//! 3. Feed each outcome back via [`FlowEngine::complete`].
//! 4. Repeat until [`FlowEngine::is_finished`] is `true`.

use std::collections::BTreeMap;

use acc_core::Harness;
use acc_core::command::Attachment;
use acc_core::event::Usage;
use acc_core::harness::Launcher;
use acc_core::policy::Policy;
use acc_core::sandbox::Sandbox;
use acc_core::session::SpendCap;
use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Value, json};

use crate::error::{FlowError, Result};
use crate::extract::extract_json;
use crate::spec::{
    AgentDefaults, AgentSpec, ConflictPolicy, GateSpec, MapSpec, MergeStrategy, Node, OutputFormat,
    RetrySpec, ShellSpec, Workflow, WorktreeSpec,
};
use crate::template;

/// Version of [`FlowSnapshot`].
pub const SNAPSHOT_VERSION: u32 = 2;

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

/// A git worktree allocated for a [`Node::Worktree`] block.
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

/// Summary of git changes captured from a [`Node::Worktree`] block.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffStats {
    pub files: usize,
    pub added: usize,
    pub removed: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// Standardized output produced by every [`Node`] brick.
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
    /// Unified diff stats captured by a [`Node::Worktree`] block, if any.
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

/// An executable action emitted by [`FlowEngine::poll`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    /// Create (or reuse) an isolated git worktree for a [`Node::Worktree`] block.
    PrepareWorktree(WorktreeTask),
    /// Capture unified git diff stats for a [`Node::Worktree`] block.
    CaptureDiff(DiffTask),
    /// Launch and run an ACC agent session.
    RunAgent(Box<AgentTask>),
    /// Execute a POSIX shell command on the target host.
    RunShell(ShellTask),
    /// Merge isolated worktrees produced by a `Parallel` or `Map` node.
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
    /// Inherited worktree context from an enclosing [`Node::Worktree`] or prior step.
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

/// Worktree integration task emitted after a `Parallel` or `Map` finishes.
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

/// Result supplied back to [`FlowEngine::complete`] for a dispatched [`Action`].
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
    pub logical_id: String,
    pub kind: String,
    pub status: NodeStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_kind: Option<AgentFailureKind>,
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<NodeOutput>,
}

/// Serializable snapshot of a [`FlowEngine`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FlowSnapshot {
    pub version: u32,
    pub run_id: String,
    pub workflow: Workflow,
    pub inputs: BTreeMap<String, Value>,
    pub next_task_seq: u64,
    pub root: ExecNode,
}

/// Sans-IO composable workflow execution engine.
#[derive(Debug, Clone)]
pub struct FlowEngine {
    run_id: String,
    workflow: Workflow,
    inputs: BTreeMap<String, Value>,
    next_task_seq: u64,
    root: ExecNode,
}

/// Live execution tree node (serialized inside [`FlowSnapshot`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExecNode {
    pub instance_id: String,
    pub logical_id: String,
    pub status: NodeStatus,
    /// Local template bindings inherited from enclosing `Map` / `Retry` nodes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub local_bindings: BTreeMap<String, Value>,
    /// Inherited worktree context from an enclosing [`Node::Worktree`] or prior step.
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
        merge: MergeStrategy,
        on_conflict: ConflictPolicy,
        active_merge_task_id: Option<String>,
    },
    Map {
        spec: Box<MapSpec>,
        expanded: bool,
        children: Vec<ExecNode>,
        active_merge_task_id: Option<String>,
    },
}

impl FlowEngine {
    /// Creates a new workflow engine after validating `workflow` and resolving
    /// declared `inputs` (applying defaults and checking required inputs).
    pub fn new(
        run_id: impl Into<String>,
        workflow: Workflow,
        provided_inputs: BTreeMap<String, Value>,
    ) -> Result<Self> {
        workflow.validate()?;
        let run_id = run_id.into();
        if !crate::spec::valid_id(&run_id) {
            return Err(FlowError::Validation(format!(
                "invalid run_id {run_id:?}: must be 1..=64 ASCII [A-Za-z0-9_-]"
            )));
        }

        let mut inputs = provided_inputs;
        for (name, spec) in &workflow.inputs {
            if !inputs.contains_key(name) {
                if let Some(def) = &spec.default {
                    inputs.insert(name.clone(), def.clone());
                } else if spec.required {
                    return Err(FlowError::MissingInput { name: name.clone() });
                }
            }
        }

        let root = instantiate_node(
            &workflow.root,
            workflow.root.id().to_owned(),
            BTreeMap::new(),
            None,
            BTreeMap::new(),
            None,
        );

        Ok(Self {
            run_id,
            workflow,
            inputs,
            next_task_seq: 1,
            root,
        })
    }

    /// Restores an engine from a previously saved [`FlowSnapshot`].
    pub fn restore(snapshot: FlowSnapshot) -> Result<Self> {
        if snapshot.version != SNAPSHOT_VERSION {
            return Err(FlowError::Snapshot(format!(
                "unsupported snapshot version {} (expected {SNAPSHOT_VERSION})",
                snapshot.version
            )));
        }
        snapshot.workflow.validate()?;
        Ok(Self {
            run_id: snapshot.run_id,
            workflow: snapshot.workflow,
            inputs: snapshot.inputs,
            next_task_seq: snapshot.next_task_seq,
            root: snapshot.root,
        })
    }

    /// Captures a serializable snapshot of the engine's current state.
    pub fn snapshot(&self) -> FlowSnapshot {
        FlowSnapshot {
            version: SNAPSHOT_VERSION,
            run_id: self.run_id.clone(),
            workflow: self.workflow.clone(),
            inputs: self.inputs.clone(),
            next_task_seq: self.next_task_seq,
            root: self.root.clone(),
        }
    }

    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn workflow(&self) -> &Workflow {
        &self.workflow
    }

    pub fn inputs(&self) -> &BTreeMap<String, Value> {
        &self.inputs
    }

    /// Current top-level status of the workflow.
    pub fn status(&self) -> FlowStatus {
        match &self.root.status {
            NodeStatus::Completed => FlowStatus::Completed,
            NodeStatus::Failed { .. } => FlowStatus::Failed,
            NodeStatus::WaitingGate => FlowStatus::WaitingForGate,
            NodeStatus::Pending | NodeStatus::Running | NodeStatus::Merging | NodeStatus::Skipped => {
                if has_waiting_gate(&self.root) {
                    FlowStatus::WaitingForGate
                } else {
                    FlowStatus::Running
                }
            }
        }
    }

    /// Returns `true` once the root node has reached `Completed` or `Failed`.
    pub fn is_finished(&self) -> bool {
        self.root.status.is_terminal()
    }

    /// Final output of the root node once completed.
    pub fn output(&self) -> Option<&NodeOutput> {
        self.root.output.as_ref()
    }

    /// Error message if the workflow failed.
    pub fn error(&self) -> Option<&str> {
        match &self.root.status {
            NodeStatus::Failed { error } => Some(error.as_str()),
            _ => None,
        }
    }

    /// Flattened trace of every instantiated node (depth-first) for UI/CLI status.
    pub fn traces(&self) -> Vec<NodeTrace> {
        let mut out = Vec::new();
        collect_traces(&self.root, &mut out);
        out
    }

    /// Advances the state machine and returns all newly ready [`Action`]s.
    pub fn poll(&mut self) -> Vec<Action> {
        let mut actions = Vec::new();
        let ctx_env = EngineEnv {
            run_id: &self.run_id,
            defaults: &self.workflow.defaults,
            inputs: &self.inputs,
        };
        poll_node(&mut self.root, &ctx_env, &mut self.next_task_seq, &mut actions);
        actions
    }

    /// Delivers the outcome of an in-flight [`Action`] back to the state machine.
    pub fn complete(&mut self, result: TaskResult) -> Result<()> {
        let handled = complete_node(&mut self.root, &result.task_id, &result.outcome);
        if !handled {
            return Err(FlowError::UnknownTask(result.task_id));
        }
        Ok(())
    }
}

struct EngineEnv<'a> {
    run_id: &'a str,
    defaults: &'a AgentDefaults,
    inputs: &'a BTreeMap<String, Value>,
}

fn instantiate_node(
    node: &Node,
    instance_id: String,
    local_bindings: BTreeMap<String, Value>,
    inherited_worktree: Option<WorktreeRef>,
    inherited_steps: BTreeMap<String, NodeOutput>,
    prev_output: Option<NodeOutput>,
) -> ExecNode {
    let logical_id = node.id().to_owned();
    let kind = match node {
        Node::Agent(spec) => ExecKind::Agent {
            spec: spec.clone(),
            failure_kind: None,
            active_task_id: None,
        },
        Node::Shell(spec) => ExecKind::Shell {
            spec: spec.clone(),
            active_task_id: None,
        },
        Node::Worktree(spec) => {
            let child = instantiate_node(
                &spec.body,
                format!("{instance_id}/{}", spec.body.id()),
                local_bindings.clone(),
                inherited_worktree.clone(),
                inherited_steps.clone(),
                prev_output.clone(),
            );
            ExecKind::Worktree {
                spec: Box::new(spec.clone()),
                worktree: None,
                active_prepare_task_id: None,
                active_diff_task_id: None,
                diff_done: false,
                diff: None,
                child: Box::new(child),
            }
        }
        Node::Retry(spec) => {
            let child = instantiate_node(
                &spec.body,
                format!("{instance_id}/{}", spec.body.id()),
                local_bindings.clone(),
                inherited_worktree.clone(),
                inherited_steps.clone(),
                prev_output.clone(),
            );
            ExecKind::Retry {
                spec: Box::new(spec.clone()),
                attempt: 1,
                last_error: None,
                child: Box::new(child),
            }
        }
        Node::Gate(spec) => ExecKind::Gate {
            spec: spec.clone(),
            active_task_id: None,
        },
        Node::Sequence(spec) => {
            let children = spec
                .steps
                .iter()
                .map(|child| {
                    instantiate_node(
                        child,
                        format!("{instance_id}/{}", child.id()),
                        local_bindings.clone(),
                        inherited_worktree.clone(),
                        inherited_steps.clone(),
                        prev_output.clone(),
                    )
                })
                .collect();
            ExecKind::Sequence {
                children,
                current: 0,
                local_steps: inherited_steps.clone(),
            }
        }
        Node::Parallel(spec) => {
            let children = spec
                .branches
                .iter()
                .map(|branch| {
                    instantiate_node(
                        branch,
                        format!("{instance_id}/{}", branch.id()),
                        local_bindings.clone(),
                        inherited_worktree.clone(),
                        inherited_steps.clone(),
                        prev_output.clone(),
                    )
                })
                .collect();
            ExecKind::Parallel {
                children,
                max_concurrency: spec.max_concurrency,
                fail_fast: spec.fail_fast,
                merge: spec.merge,
                on_conflict: spec.on_conflict,
                active_merge_task_id: None,
            }
        }
        Node::Map(spec) => ExecKind::Map {
            spec: Box::new(spec.clone()),
            expanded: false,
            children: Vec::new(),
            active_merge_task_id: None,
        },
    };

    ExecNode {
        instance_id,
        logical_id,
        status: NodeStatus::Pending,
        local_bindings,
        inherited_worktree,
        inherited_steps,
        prev_output,
        output: None,
        kind,
    }
}

fn build_context(
    inputs: &BTreeMap<String, Value>,
    steps: &BTreeMap<String, NodeOutput>,
    prev: Option<&NodeOutput>,
    local_bindings: &BTreeMap<String, Value>,
) -> Value {
    let mut root = JsonMap::new();

    let inputs_obj: JsonMap<String, Value> = inputs.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    root.insert("inputs".to_owned(), Value::Object(inputs_obj));

    let steps_obj: JsonMap<String, Value> = steps
        .iter()
        .map(|(k, out)| (k.clone(), out.to_context_value()))
        .collect();
    root.insert("steps".to_owned(), Value::Object(steps_obj));

    if let Some(p) = prev {
        root.insert("prev".to_owned(), p.to_context_value());
    } else {
        root.insert("prev".to_owned(), Value::Null);
    }

    for (k, v) in local_bindings {
        root.insert(k.clone(), v.clone());
    }

    Value::Object(root)
}

fn next_id(seq: &mut u64, prefix: &str) -> String {
    let id = format!("{prefix}-{}", *seq);
    *seq += 1;
    id
}

/// Generates a valid ACC worktree name (`[A-Za-z0-9_-]{1,64}`).
fn make_worktree_name(run_id: &str, seq: u64, step_id: &str) -> String {
    let clean = |s: &str, max: usize| -> String {
        s.chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .take(max)
            .collect()
    };
    let r = clean(run_id, 18);
    let st = clean(step_id, 24);
    let candidate = format!("fl-{r}-{seq}-{st}");
    if candidate.len() <= 64 {
        candidate
    } else {
        candidate.chars().take(64).collect()
    }
}

fn poll_node(node: &mut ExecNode, env: &EngineEnv<'_>, seq: &mut u64, actions: &mut Vec<Action>) {
    if node.status.is_terminal() {
        return;
    }

    let instance_id = node.instance_id.clone();
    let logical_id = node.logical_id.clone();
    let inherited_worktree = node.inherited_worktree.clone();
    let inherited_steps = node.inherited_steps.clone();
    let prev_output = node.prev_output.clone();
    let local_bindings = node.local_bindings.clone();

    match &mut node.kind {
        ExecKind::Agent {
            spec, active_task_id, ..
        } => {
            if active_task_id.is_some() {
                return;
            }
            let ctx = build_context(
                env.inputs,
                &inherited_steps,
                prev_output.as_ref(),
                &local_bindings,
            );

            let rendered_prompt = match template::render(&spec.prompt, &ctx, &instance_id) {
                Ok(mut p) => {
                    if let Some(retry_err) = local_bindings
                        .get("retry")
                        .and_then(|v| v.get("error"))
                        .and_then(Value::as_str)
                        && !spec.prompt.contains("retry.error")
                    {
                        p.push_str("\n\nThe previous attempt failed with:\n");
                        p.push_str(retry_err);
                        p.push_str("\n\nPlease address this issue and try again.");
                    }
                    p
                }
                Err(e) => {
                    node.status = NodeStatus::Failed { error: e.to_string() };
                    return;
                }
            };

            let rendered_system = match &spec.system_prompt {
                Some(sys) => match template::render(sys, &ctx, &instance_id) {
                    Ok(s) => Some(s),
                    Err(e) => {
                        node.status = NodeStatus::Failed { error: e.to_string() };
                        return;
                    }
                },
                None => None,
            };

            let task_id = next_id(seq, "agent");
            let mut labels = spec.labels.clone();
            labels.insert("acc.flow.run".to_owned(), env.run_id.to_owned());
            labels.insert("acc.flow.step".to_owned(), instance_id.clone());

            let task = AgentTask {
                task_id: task_id.clone(),
                instance_id,
                step_id: logical_id,
                harness: spec.harness,
                model: spec.model.clone(),
                prompt: rendered_prompt,
                attachments: spec.attachments.clone(),
                system_prompt: rendered_system,
                permission: spec
                    .permission
                    .clone()
                    .or_else(|| env.defaults.permission.clone()),
                agent: spec.agent.clone(),
                account: spec.account.clone().or_else(|| env.defaults.account.clone()),
                launcher: spec.launcher.clone().or_else(|| env.defaults.launcher.clone()),
                sandbox: spec.sandbox.clone().or_else(|| env.defaults.sandbox.clone()),
                require_sandbox: spec.require_sandbox.unwrap_or(env.defaults.require_sandbox),
                policy: spec.policy.clone().or_else(|| env.defaults.policy.clone()),
                spend_cap: spec.spend_cap.or(env.defaults.spend_cap),
                ask_for_plan: spec.ask_for_plan,
                output: spec.output,
                timeout_secs: spec.timeout_secs.or(env.defaults.timeout_secs),
                labels,
                worktree: inherited_worktree,
            };

            *active_task_id = Some(task_id);
            node.status = NodeStatus::Running;
            actions.push(Action::RunAgent(Box::new(task)));
        }

        ExecKind::Shell { spec, active_task_id } => {
            if active_task_id.is_some() {
                return;
            }
            let ctx = build_context(
                env.inputs,
                &inherited_steps,
                prev_output.as_ref(),
                &local_bindings,
            );
            let command = match template::render(&spec.command, &ctx, &instance_id) {
                Ok(c) => c,
                Err(e) => {
                    node.status = NodeStatus::Failed { error: e.to_string() };
                    return;
                }
            };
            let mut env_rendered = BTreeMap::new();
            for (k, v) in &spec.env {
                match template::render(v, &ctx, &instance_id) {
                    Ok(rendered) => {
                        env_rendered.insert(k.clone(), rendered);
                    }
                    Err(e) => {
                        node.status = NodeStatus::Failed { error: e.to_string() };
                        return;
                    }
                }
            }
            let task_id = next_id(seq, "shell");
            *active_task_id = Some(task_id.clone());
            node.status = NodeStatus::Running;
            actions.push(Action::RunShell(ShellTask {
                task_id,
                instance_id,
                step_id: logical_id,
                command,
                env: env_rendered,
                output: spec.output,
                timeout_secs: spec.timeout_secs.or(env.defaults.timeout_secs),
                allow_failure: spec.allow_failure,
                worktree: inherited_worktree,
            }));
        }

        ExecKind::Worktree {
            spec,
            worktree,
            active_prepare_task_id,
            active_diff_task_id,
            diff_done,
            diff,
            child,
        } => {
            if active_prepare_task_id.is_some() || active_diff_task_id.is_some() {
                return;
            }

            // Phase 1: Prepare the isolated worktree once.
            if worktree.is_none() {
                let ctx = build_context(
                    env.inputs,
                    &inherited_steps,
                    prev_output.as_ref(),
                    &local_bindings,
                );
                let rendered_branch = match &spec.branch {
                    Some(b) => match template::render(b, &ctx, &instance_id) {
                        Ok(s) => Some(s),
                        Err(e) => {
                            node.status = NodeStatus::Failed { error: e.to_string() };
                            return;
                        }
                    },
                    None => None,
                };
                let resolved_base = spec
                    .base
                    .clone()
                    .or_else(|| inherited_worktree.as_ref().map(|w| w.branch.clone()))
                    .or_else(|| env.defaults.worktree_base.clone());
                let wt_name = match &spec.name {
                    Some(explicit) => explicit.clone(),
                    None => {
                        let generated = make_worktree_name(env.run_id, *seq, &logical_id);
                        *seq += 1;
                        generated
                    }
                };
                let task_id = next_id(seq, "worktree");
                *active_prepare_task_id = Some(task_id.clone());
                node.status = NodeStatus::Running;
                actions.push(Action::PrepareWorktree(WorktreeTask {
                    task_id,
                    instance_id,
                    step_id: logical_id,
                    name: wt_name,
                    base: resolved_base,
                    branch: rendered_branch,
                    fetch: spec.fetch || env.defaults.worktree_fetch,
                }));
                return;
            }

            // Phase 2: Drive child inside the prepared worktree.
            if !child.status.is_terminal() {
                if child.status == NodeStatus::Pending {
                    propagate_context(
                        child,
                        &inherited_steps,
                        prev_output.as_ref(),
                        worktree.as_ref(),
                        &local_bindings,
                    );
                }
                poll_node(child, env, seq, actions);
                if child.status == NodeStatus::WaitingGate {
                    node.status = NodeStatus::WaitingGate;
                    return;
                }
                if !child.status.is_terminal() {
                    node.status = NodeStatus::Running;
                    return;
                }
            }

            // Phase 3: Child is terminal — capture unified diff once (even on failure,
            // since partial edits may exist).
            if !*diff_done {
                if let Some(wt) = worktree.clone() {
                    let task_id = next_id(seq, "diff");
                    *active_diff_task_id = Some(task_id.clone());
                    node.status = NodeStatus::Running;
                    actions.push(Action::CaptureDiff(DiffTask {
                        task_id,
                        instance_id,
                        step_id: logical_id,
                        worktree: wt,
                    }));
                    return;
                }
                *diff_done = true;
            }

            // Phase 4: Finalize output with worktree + diff attached.
            let mut out = child.output.clone().unwrap_or_default();
            out.worktree = worktree.clone();
            out.diff = diff.clone();
            node.output = Some(out);
            match &child.status {
                NodeStatus::Failed { error } => {
                    node.status = NodeStatus::Failed { error: error.clone() };
                }
                _ => {
                    node.status = NodeStatus::Completed;
                }
            }
        }

        ExecKind::Retry {
            spec,
            attempt,
            last_error,
            child,
        } => {
            node.status = NodeStatus::Running;
            loop {
                if child.status == NodeStatus::Pending {
                    let mut bindings = local_bindings.clone();
                    let mut retry_obj = JsonMap::new();
                    retry_obj.insert("attempt".to_owned(), json!(*attempt));
                    if let Some(err) = last_error.as_deref() {
                        retry_obj.insert("error".to_owned(), Value::String(err.to_owned()));
                    }
                    bindings.insert("retry".to_owned(), Value::Object(retry_obj));
                    propagate_context(
                        child,
                        &inherited_steps,
                        prev_output.as_ref(),
                        inherited_worktree.as_ref(),
                        &bindings,
                    );
                }

                poll_node(child, env, seq, actions);

                match &child.status {
                    NodeStatus::Completed => {
                        node.output = child.output.clone();
                        node.status = NodeStatus::Completed;
                        return;
                    }
                    NodeStatus::Failed { error } => {
                        let err = error.clone();
                        if *attempt <= spec.max_retries {
                            *last_error = Some(err);
                            *attempt += 1;
                            let mut bindings = local_bindings.clone();
                            bindings.insert(
                                "retry".to_owned(),
                                json!({
                                    "attempt": *attempt,
                                    "error": last_error.as_deref().unwrap_or_default(),
                                }),
                            );
                            **child = instantiate_node(
                                &spec.body,
                                format!("{instance_id}/{}", spec.body.id()),
                                bindings,
                                inherited_worktree.clone(),
                                inherited_steps.clone(),
                                prev_output.clone(),
                            );
                            continue;
                        }
                        node.output = child.output.clone();
                        node.status = NodeStatus::Failed { error: err };
                        return;
                    }
                    NodeStatus::WaitingGate => {
                        node.status = NodeStatus::WaitingGate;
                        return;
                    }
                    _ => return,
                }
            }
        }

        ExecKind::Gate { spec, active_task_id } => {
            if active_task_id.is_some() {
                return;
            }
            let ctx = build_context(
                env.inputs,
                &inherited_steps,
                prev_output.as_ref(),
                &local_bindings,
            );
            let prompt = match template::render(&spec.prompt, &ctx, &instance_id) {
                Ok(p) => p,
                Err(e) => {
                    node.status = NodeStatus::Failed { error: e.to_string() };
                    return;
                }
            };
            let task_id = next_id(seq, "gate");
            *active_task_id = Some(task_id.clone());
            node.status = NodeStatus::WaitingGate;
            actions.push(Action::AwaitGate(GateTask {
                task_id,
                instance_id,
                step_id: logical_id,
                prompt,
            }));
        }

        ExecKind::Sequence {
            children,
            current,
            local_steps,
        } => {
            node.status = NodeStatus::Running;
            loop {
                if *current >= children.len() {
                    let last_out = children.last().and_then(|c| c.output.clone()).unwrap_or_default();
                    node.output = Some(last_out);
                    node.status = NodeStatus::Completed;
                    return;
                }

                let prev = if *current == 0 {
                    prev_output.clone()
                } else {
                    children[*current - 1].output.clone()
                };
                let cur_wt = prev
                    .as_ref()
                    .and_then(|o| o.worktree.clone())
                    .or_else(|| inherited_worktree.clone());

                let child = &mut children[*current];
                if child.status == NodeStatus::Pending {
                    propagate_context(
                        child,
                        local_steps,
                        prev.as_ref(),
                        cur_wt.as_ref(),
                        &local_bindings,
                    );
                }

                poll_node(child, env, seq, actions);

                match &child.status {
                    NodeStatus::Completed => {
                        if let Some(out) = child.output.clone() {
                            local_steps.insert(child.logical_id.clone(), out);
                        }
                        collect_named_outputs(child, local_steps);
                        *current += 1;
                    }
                    NodeStatus::Failed { error } => {
                        let err = error.clone();
                        node.output = child.output.clone();
                        for remaining in children.iter_mut().skip(*current + 1) {
                            remaining.status = NodeStatus::Skipped;
                        }
                        node.status = NodeStatus::Failed { error: err };
                        return;
                    }
                    NodeStatus::WaitingGate => {
                        node.status = NodeStatus::WaitingGate;
                        return;
                    }
                    _ => return,
                }
            }
        }

        ExecKind::Parallel {
            children,
            max_concurrency,
            fail_fast,
            merge,
            on_conflict,
            active_merge_task_id,
        } => {
            if active_merge_task_id.is_some() {
                return;
            }
            node.status = NodeStatus::Running;

            for child in children.iter_mut() {
                if child.status.is_active() {
                    poll_node(child, env, seq, actions);
                }
            }

            let failed_err = first_failure(children);
            if *fail_fast && failed_err.is_some() {
                for c in children.iter_mut() {
                    if c.status == NodeStatus::Pending {
                        c.status = NodeStatus::Skipped;
                    }
                }
            } else {
                let mut active_count = children.iter().filter(|c| c.status.is_active()).count();
                let limit = max_concurrency.unwrap_or(usize::MAX);
                for child in children.iter_mut() {
                    if child.status != NodeStatus::Pending {
                        continue;
                    }
                    if active_count >= limit {
                        break;
                    }
                    poll_node(child, env, seq, actions);
                    if child.status.is_active() {
                        active_count += 1;
                    }
                }
            }

            if children.iter().any(|c| c.status == NodeStatus::WaitingGate) {
                node.status = NodeStatus::WaitingGate;
            }

            if children.iter().all(|c| c.status.is_terminal()) {
                if let Some(err) = first_failure(children) {
                    node.output = Some(aggregate_parallel_output(children));
                    node.status = NodeStatus::Failed { error: err };
                    return;
                }

                let worktrees = collect_child_worktrees(children);
                if *merge != MergeStrategy::None && !worktrees.is_empty() {
                    let task_id = next_id(seq, "merge");
                    *active_merge_task_id = Some(task_id.clone());
                    node.status = NodeStatus::Merging;
                    actions.push(Action::MergeWorktrees(MergeTask {
                        task_id,
                        instance_id,
                        step_id: logical_id,
                        worktrees,
                        strategy: *merge,
                        on_conflict: *on_conflict,
                    }));
                    return;
                }

                node.output = Some(aggregate_parallel_output(children));
                node.status = NodeStatus::Completed;
            }
        }

        ExecKind::Map {
            spec,
            expanded,
            children,
            active_merge_task_id,
        } => {
            if active_merge_task_id.is_some() {
                return;
            }
            node.status = NodeStatus::Running;

            if !*expanded {
                let ctx = build_context(
                    env.inputs,
                    &inherited_steps,
                    prev_output.as_ref(),
                    &local_bindings,
                );
                let items = match template::resolve_path(&ctx, &spec.items_from) {
                    Some(Value::Array(arr)) => arr.clone(),
                    Some(other) => {
                        node.status = NodeStatus::Failed {
                            error: FlowError::InvalidMapItems {
                                node_id: logical_id,
                                expr: spec.items_from.clone(),
                                reason: format!("got {} instead of array", json_type_name(other)),
                            }
                            .to_string(),
                        };
                        return;
                    }
                    None => {
                        node.status = NodeStatus::Failed {
                            error: FlowError::InvalidMapItems {
                                node_id: logical_id,
                                expr: spec.items_from.clone(),
                                reason: "path not found in workflow context".to_owned(),
                            }
                            .to_string(),
                        };
                        return;
                    }
                };

                for (idx, item) in items.into_iter().enumerate() {
                    let mut bindings = local_bindings.clone();
                    bindings.insert(spec.item_var.clone(), item);
                    bindings.insert("item_index".to_owned(), Value::from(idx));
                    let child_inst = format!("{instance_id}[{idx}]/{}", spec.body.id());
                    let child = instantiate_node(
                        &spec.body,
                        child_inst,
                        bindings,
                        inherited_worktree.clone(),
                        inherited_steps.clone(),
                        prev_output.clone(),
                    );
                    children.push(child);
                }
                *expanded = true;
            }

            if children.is_empty() {
                node.output = Some(NodeOutput {
                    text: String::new(),
                    json: Some(Value::Array(Vec::new())),
                    worktree: inherited_worktree,
                    ..NodeOutput::default()
                });
                node.status = NodeStatus::Completed;
                return;
            }

            for child in children.iter_mut() {
                if child.status.is_active() {
                    poll_node(child, env, seq, actions);
                }
            }

            let failed_err = first_failure(children);
            if spec.fail_fast && failed_err.is_some() {
                for c in children.iter_mut() {
                    if c.status == NodeStatus::Pending {
                        c.status = NodeStatus::Skipped;
                    }
                }
            } else {
                let mut active_count = children.iter().filter(|c| c.status.is_active()).count();
                let limit = spec.max_concurrency.unwrap_or(usize::MAX);
                for child in children.iter_mut() {
                    if child.status != NodeStatus::Pending {
                        continue;
                    }
                    if active_count >= limit {
                        break;
                    }
                    poll_node(child, env, seq, actions);
                    if child.status.is_active() {
                        active_count += 1;
                    }
                }
            }

            if children.iter().any(|c| c.status == NodeStatus::WaitingGate) {
                node.status = NodeStatus::WaitingGate;
            }

            if children.iter().all(|c| c.status.is_terminal()) {
                if let Some(err) = first_failure(children) {
                    node.output = Some(aggregate_map_output(children));
                    node.status = NodeStatus::Failed { error: err };
                    return;
                }

                let worktrees = collect_child_worktrees(children);
                if spec.merge != MergeStrategy::None && !worktrees.is_empty() {
                    let task_id = next_id(seq, "merge");
                    *active_merge_task_id = Some(task_id.clone());
                    node.status = NodeStatus::Merging;
                    actions.push(Action::MergeWorktrees(MergeTask {
                        task_id,
                        instance_id,
                        step_id: logical_id,
                        worktrees,
                        strategy: spec.merge,
                        on_conflict: spec.on_conflict,
                    }));
                    return;
                }

                node.output = Some(aggregate_map_output(children));
                node.status = NodeStatus::Completed;
            }
        }
    }
}

fn complete_node(node: &mut ExecNode, task_id: &str, outcome: &TaskOutcome) -> bool {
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
            complete_node(child, task_id, outcome)
        }

        ExecKind::Retry { child, .. } => complete_node(child, task_id, outcome),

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

        ExecKind::Sequence { children, .. } => {
            for child in children.iter_mut() {
                if complete_node(child, task_id, outcome) {
                    return true;
                }
            }
            false
        }

        ExecKind::Parallel {
            children,
            active_merge_task_id,
            on_conflict,
            ..
        } => {
            if active_merge_task_id.as_deref() == Some(task_id) {
                *active_merge_task_id = None;
                return finish_merge(
                    &mut node.status,
                    &mut node.output,
                    children,
                    outcome,
                    *on_conflict,
                    true,
                );
            }
            for child in children.iter_mut() {
                if complete_node(child, task_id, outcome) {
                    return true;
                }
            }
            false
        }

        ExecKind::Map {
            spec,
            children,
            active_merge_task_id,
            ..
        } => {
            if active_merge_task_id.as_deref() == Some(task_id) {
                *active_merge_task_id = None;
                let on_conflict = spec.on_conflict;
                return finish_merge(
                    &mut node.status,
                    &mut node.output,
                    children,
                    outcome,
                    on_conflict,
                    false,
                );
            }
            for child in children.iter_mut() {
                if complete_node(child, task_id, outcome) {
                    return true;
                }
            }
            false
        }
    }
}

fn finish_merge(
    status: &mut NodeStatus,
    output: &mut Option<NodeOutput>,
    children: &[ExecNode],
    outcome: &TaskOutcome,
    on_conflict: ConflictPolicy,
    is_parallel: bool,
) -> bool {
    match outcome {
        TaskOutcome::MergeCompleted {
            merged,
            skipped,
            error,
        } => {
            if let Some(err) = error
                && on_conflict == ConflictPolicy::Fail
            {
                *status = NodeStatus::Failed {
                    error: format!("worktree merge failed: {err}"),
                };
                return true;
            }
            let mut out = if is_parallel {
                aggregate_parallel_output(children)
            } else {
                aggregate_map_output(children)
            };
            if let Some(Value::Object(ref mut obj)) = out.json {
                obj.insert(
                    "_merge".to_owned(),
                    json!({ "merged": merged, "skipped": skipped }),
                );
            }
            *output = Some(out);
            *status = NodeStatus::Completed;
            true
        }
        _ => {
            *status = NodeStatus::Failed {
                error: "mismatched task outcome for merge task".to_owned(),
            };
            true
        }
    }
}

fn propagate_context(
    node: &mut ExecNode,
    steps: &BTreeMap<String, NodeOutput>,
    prev: Option<&NodeOutput>,
    worktree: Option<&WorktreeRef>,
    bindings: &BTreeMap<String, Value>,
) {
    node.inherited_steps = steps.clone();
    node.prev_output = prev.cloned();
    node.inherited_worktree = worktree.cloned();
    for (k, v) in bindings {
        node.local_bindings.insert(k.clone(), v.clone());
    }
    match &mut node.kind {
        ExecKind::Worktree { child, .. } | ExecKind::Retry { child, .. } => {
            if child.status == NodeStatus::Pending {
                propagate_context(child, steps, prev, worktree, bindings);
            }
        }
        ExecKind::Sequence {
            children,
            local_steps,
            ..
        } => {
            *local_steps = steps.clone();
            for child in children.iter_mut() {
                if child.status == NodeStatus::Pending {
                    propagate_context(child, steps, prev, worktree, bindings);
                }
            }
        }
        ExecKind::Parallel { children, .. } => {
            for child in children.iter_mut() {
                if child.status == NodeStatus::Pending {
                    propagate_context(child, steps, prev, worktree, bindings);
                }
            }
        }
        ExecKind::Agent { .. } | ExecKind::Shell { .. } | ExecKind::Gate { .. } | ExecKind::Map { .. } => {}
    }
}

fn collect_named_outputs(node: &ExecNode, target: &mut BTreeMap<String, NodeOutput>) {
    match &node.kind {
        ExecKind::Worktree { child, .. } | ExecKind::Retry { child, .. } => {
            if let Some(out) = &child.output {
                target.insert(child.logical_id.clone(), out.clone());
            }
            collect_named_outputs(child, target);
        }
        ExecKind::Sequence { children, .. } | ExecKind::Parallel { children, .. } => {
            for child in children {
                if let Some(out) = &child.output {
                    target.insert(child.logical_id.clone(), out.clone());
                }
                collect_named_outputs(child, target);
            }
        }
        ExecKind::Agent { .. } | ExecKind::Shell { .. } | ExecKind::Gate { .. } | ExecKind::Map { .. } => {}
    }
}

fn first_failure(children: &[ExecNode]) -> Option<String> {
    children.iter().find_map(|c| match &c.status {
        NodeStatus::Failed { error } => Some(format!("{}: {error}", c.instance_id)),
        _ => None,
    })
}

fn collect_child_worktrees(children: &[ExecNode]) -> Vec<WorktreeRef> {
    let mut out = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for child in children {
        if let Some(wt) = child.output.as_ref().and_then(|o| o.worktree.as_ref())
            && seen.insert(wt.name.clone())
        {
            out.push(wt.clone());
        }
    }
    out
}

fn aggregate_parallel_output(children: &[ExecNode]) -> NodeOutput {
    let mut obj = JsonMap::new();
    let mut lines = Vec::new();
    for child in children {
        if let Some(out) = &child.output {
            let val = out
                .json
                .clone()
                .unwrap_or_else(|| Value::String(out.text.clone()));
            obj.insert(child.logical_id.clone(), val);
            lines.push(format!("[{}]\n{}", child.logical_id, out.text.trim()));
        }
    }
    NodeOutput {
        text: lines.join("\n\n"),
        json: Some(Value::Object(obj)),
        ..NodeOutput::default()
    }
}

fn aggregate_map_output(children: &[ExecNode]) -> NodeOutput {
    let mut arr = Vec::with_capacity(children.len());
    let mut lines = Vec::with_capacity(children.len());
    for (idx, child) in children.iter().enumerate() {
        if let Some(out) = &child.output {
            arr.push(out.to_context_value());
            lines.push(format!("[{idx}] {}", out.text.trim()));
        }
    }
    NodeOutput {
        text: lines.join("\n\n"),
        json: Some(Value::Array(arr)),
        ..NodeOutput::default()
    }
}

fn has_waiting_gate(node: &ExecNode) -> bool {
    if node.status == NodeStatus::WaitingGate {
        return true;
    }
    match &node.kind {
        ExecKind::Worktree { child, .. } | ExecKind::Retry { child, .. } => has_waiting_gate(child),
        ExecKind::Sequence { children, .. }
        | ExecKind::Parallel { children, .. }
        | ExecKind::Map { children, .. } => children.iter().any(has_waiting_gate),
        ExecKind::Agent { .. } | ExecKind::Shell { .. } | ExecKind::Gate { .. } => false,
    }
}

fn collect_traces(node: &ExecNode, out: &mut Vec<NodeTrace>) {
    let (kind, attempts, failure_kind) = match &node.kind {
        ExecKind::Agent { failure_kind, .. } => ("agent", 1, *failure_kind),
        ExecKind::Shell { .. } => ("shell", 1, None),
        ExecKind::Worktree { .. } => ("worktree", 1, None),
        ExecKind::Retry { attempt, .. } => ("retry", *attempt, None),
        ExecKind::Gate { .. } => ("gate", 1, None),
        ExecKind::Sequence { .. } => ("sequence", 1, None),
        ExecKind::Parallel { .. } => ("parallel", 1, None),
        ExecKind::Map { .. } => ("map", 1, None),
    };
    out.push(NodeTrace {
        instance_id: node.instance_id.clone(),
        logical_id: node.logical_id.clone(),
        kind: kind.to_owned(),
        status: node.status.clone(),
        failure_kind,
        attempts,
        output: node.output.clone(),
    });
    match &node.kind {
        ExecKind::Worktree { child, .. } | ExecKind::Retry { child, .. } => {
            collect_traces(child, out);
        }
        ExecKind::Sequence { children, .. }
        | ExecKind::Parallel { children, .. }
        | ExecKind::Map { children, .. } => {
            for child in children {
                collect_traces(child, out);
            }
        }
        ExecKind::Agent { .. } | ExecKind::Shell { .. } | ExecKind::Gate { .. } => {}
    }
}

fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}
