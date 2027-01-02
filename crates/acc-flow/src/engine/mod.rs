//! Sans-IO composable workflow state machine.
//!
//! [`FlowEngine`] owns zero sockets, processes, or async runtimes. Every node
//! in the recursive [`crate::Node`] tree does one job and yields a
//! [`NodeOutput`]:
//!
//! 1. Call [`FlowEngine::poll`] to obtain all ready [`Action`]s respecting
//!    sequence order, data dependencies, and `Parallel`/`Map` concurrency caps.
//! 2. Execute each action (prepare a worktree, run an ACC agent, run a shell
//!    command, capture a worktree diff, merge worktrees, or ask at a gate).
//! 3. Feed each outcome back via [`FlowEngine::complete`].
//! 4. Repeat until [`FlowEngine::is_finished`] is `true`.

mod eval;
mod types;

use std::collections::BTreeMap;

use serde_json::Value;

use crate::error::{FlowError, Result};
use crate::spec::Workflow;

use eval::{EngineEnv, collect_traces, complete_node, has_waiting_gate, instantiate_node, poll_node};
pub use types::{
    Action, AgentFailureKind, AgentTask, DiffStats, DiffTask, ExecKind, ExecNode, FlowSnapshot, FlowStatus,
    GateTask, MergeTask, NodeOutput, NodeStatus, NodeTrace, SNAPSHOT_VERSION, ShellTask, TaskOutcome,
    TaskResult, WorktreeRef, WorktreeTask,
};

/// Sans-IO composable workflow execution engine.
#[derive(Debug, Clone)]
pub struct FlowEngine {
    run_id: String,
    workflow: Workflow,
    inputs: BTreeMap<String, Value>,
    trace_context: BTreeMap<String, String>,
    next_task_seq: u64,
    root: ExecNode,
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
            trace_context: BTreeMap::new(),
            next_task_seq: 1,
            root,
        })
    }

    /// Attaches opaque trace correlation metadata (such as W3C `traceparent`,
    /// `tracestate`, or user tags) to this workflow run. Entries are persisted
    /// in [`FlowSnapshot`] and automatically merged into every launched agent
    /// step's `LaunchRequest.labels`.
    pub fn with_trace_context(mut self, trace_context: BTreeMap<String, String>) -> Self {
        self.trace_context = trace_context;
        self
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
            trace_context: snapshot.trace_context,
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
            trace_context: self.trace_context.clone(),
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

    pub fn trace_context(&self) -> &BTreeMap<String, String> {
        &self.trace_context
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
        collect_traces(&self.root, None, &mut out);
        out
    }

    /// Advances the state machine and returns all newly ready [`Action`]s.
    pub fn poll(&mut self) -> Vec<Action> {
        self.poll_inner(None)
    }

    /// Advances the state machine at caller-supplied wall time `now_ms`,
    /// recording `started_at_ms` / `finished_at_ms` on every node transition.
    pub fn poll_at(&mut self, now_ms: u64) -> Vec<Action> {
        self.poll_inner(Some(now_ms))
    }

    fn poll_inner(&mut self, now_ms: Option<u64>) -> Vec<Action> {
        let mut actions = Vec::new();
        let ctx_env = EngineEnv {
            run_id: &self.run_id,
            defaults: &self.workflow.defaults,
            inputs: &self.inputs,
            trace_context: &self.trace_context,
            now_ms,
        };
        poll_node(&mut self.root, &ctx_env, &mut self.next_task_seq, &mut actions);
        actions
    }

    /// Delivers the outcome of an in-flight [`Action`] back to the state machine.
    pub fn complete(&mut self, result: TaskResult) -> Result<()> {
        self.complete_inner(result, None)
    }

    /// Delivers the outcome of an in-flight [`Action`] at caller-supplied wall
    /// time `now_ms`, stamping `finished_at_ms` on completed/failed nodes.
    pub fn complete_at(&mut self, result: TaskResult, now_ms: u64) -> Result<()> {
        self.complete_inner(result, Some(now_ms))
    }

    fn complete_inner(&mut self, result: TaskResult, now_ms: Option<u64>) -> Result<()> {
        let handled = complete_node(&mut self.root, &result.task_id, &result.outcome, now_ms);
        if !handled {
            return Err(FlowError::UnknownTask(result.task_id));
        }
        Ok(())
    }
}
