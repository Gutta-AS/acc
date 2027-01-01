//! Composable multi-agent workflow orchestration on top of `acc-core`.
//!
//! `acc-flow` has a single responsibility: compose heterogeneous ACC agent
//! runs, host shell steps, worktree fan-out/fan-in, and approval gates into
//! deterministic, serializable, resumable workflows.
//!
//! # Architecture
//!
//! Like `acc-core`, the core workflow engine is **sans-IO** by default:
//!
//! - [`spec`] & [`builder`]: recursive, composable [`Node`] algebra
//!   (`Agent`, `Shell`, `Sequence`, `Parallel`, `Map`, `Gate`) that serializes
//!   to JSON and YAML (feature `yaml`, on by default).
//! - [`template`] & [`extract`]: Mustache-style `{{path}}` interpolation and
//!   resilient JSON extraction (raw, fenced markdown, or balanced container).
//! - [`engine`]: [`FlowEngine`], a pure state machine (`poll()` → [`Action`]s,
//!   `complete()` ← [`TaskResult`], `snapshot()` / `restore()`). Zero sockets,
//!   processes, or async runtime required.
//! - [`presets`]: ready-made composable workflows (including
//!   [`presets::plan_decompose_swarm`]).
//! - [`runner`] (optional feature `runner`): async [`runner::FlowRunner`] built
//!   on `acc-ssh` + `tokio` that executes any [`FlowEngine`] locally or over
//!   SSH with isolated git worktrees, sandboxing, permission policies, verify
//!   commands, and sequential merge/squash integration.

pub mod builder;
pub mod engine;
pub mod error;
pub mod extract;
pub mod presets;
#[cfg(feature = "runner")]
pub mod runner;
pub mod spec;
pub mod template;

pub use builder::{AgentBuilder, MapBuilder, ParallelBuilder, ShellBuilder, WorkflowBuilder};
pub use engine::{
    Action, AgentFailureKind, AgentTask, DiffStats, FlowEngine, FlowSnapshot, FlowStatus, GateTask,
    IsolatedWorktreePlan, MergeTask, NodeOutput, NodeStatus, NodeTrace, SNAPSHOT_VERSION, ShellTask,
    TaskOutcome, TaskResult, VerifyReport, WorktreeRef,
};
pub use error::{FlowError, Result};
pub use spec::{
    AgentDefaults, AgentSpec, ConflictPolicy, GateSpec, InputSpec, MapSpec, MergeStrategy, Node,
    OutputFormat, ParallelSpec, SCHEMA_VERSION, SequenceSpec, ShellSpec, Workflow, WorktreeMode,
};
