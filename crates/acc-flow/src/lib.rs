//! Composable multi-agent workflow orchestration on top of `acc-core`.
//!
//! `acc-flow` follows the LEGO rule: every [`Node`] brick does one job, uses
//! the same connector (`Node` → `NodeOutput`), and stays independent of caller
//! filesystem/UI layout.
//!
//! - [`spec`] & [`builder`]: recursive [`Node`] algebra (`Agent`, `Shell`,
//!   `Worktree`, `Retry`, `Merge`, `Sequence`, `Parallel`, `Map`, `Gate`)
//!   serializing to JSON and YAML (feature `yaml`, on by default).
//! - [`template`] & [`extract`]: Mustache-style `{{path}}` interpolation and
//!   resilient JSON extraction (raw, fenced markdown, or balanced container).
//! - [`engine`]: sans-IO [`FlowEngine`] (`poll()` → [`Action`]s, `complete()` ←
//!   [`TaskResult`], `snapshot()` / `restore()`).
//! - [`presets`]: composable workflows (`plan_decompose_swarm`,
//!   `parallel_review_synthesize`, `race`) built purely from `Node` bricks.
//! - [`runner`] (optional feature `runner`): async [`runner::FlowRunner`] built
//!   on [`acc_ssh::ManagedSession`] + `tokio`.

pub mod builder;
pub mod engine;
pub mod error;
pub mod extract;
pub mod presets;
pub mod race;
#[cfg(feature = "runner")]
pub mod runner;
pub mod spec;
pub mod template;

pub use builder::{
    AgentBuilder, MapBuilder, MergeBuilder, ParallelBuilder, ShellBuilder, WorkflowBuilder, WorktreeBuilder,
};
pub use engine::{
    Action, AgentFailureKind, AgentTask, DiffStats, DiffTask, FlowEngine, FlowSnapshot, FlowStatus, GateTask,
    MergeTask, NodeOutput, NodeStatus, NodeTrace, SNAPSHOT_VERSION, ShellTask, TaskOutcome, TaskResult,
    WorktreeRef, WorktreeTask,
};
pub use error::{FlowError, Result};
pub use spec::{
    AgentDefaults, AgentSpec, ConflictPolicy, GateSpec, InputSpec, MapSpec, MergeSpec, MergeStrategy, Node,
    OutputFormat, ParallelSpec, RetrySpec, SCHEMA_VERSION, SequenceSpec, ShellSpec, Workflow, WorktreeSpec,
};
