//! Declarative, composable workflow specification.
//!
//! A [`Workflow`] is a tree of [`Node`] values. Every node produces a
//! [`crate::engine::NodeOutput`] and can be composed inside any combinator:
//!
//! - [`Node::Agent`]: run one agent via an ACC harness (`claude`, `codex`,
//!   `agy`/`antigravity`, `opencode`, `pi`, `cursor`, `copilot`, `vibe`).
//! - [`Node::Shell`]: run a POSIX shell command on the host.
//! - [`Node::Sequence`]: run child nodes in order, threading outputs and git
//!   branches downstream.
//! - [`Node::Parallel`]: static fan-out over a fixed list of child nodes.
//! - [`Node::Map`]: dynamic fan-out (swarm) over a JSON array produced by an
//!   upstream step or input, running any child [`Node`] per item with optional
//!   worktree merging.
//! - [`Node::Gate`]: pause for human/embedder approval before continuing.
//!
//! Specs serialize cleanly to and from JSON (and YAML with the `yaml` feature).

use std::collections::{BTreeMap, HashSet};

use acc_core::Harness;
use acc_core::command::Attachment;
use acc_core::harness::Launcher;
use acc_core::policy::Policy;
use acc_core::sandbox::Sandbox;
use acc_core::session::SpendCap;
use serde::{Deserialize, Deserializer, Serialize};

use crate::error::{FlowError, Result};
use crate::template;

/// Current workflow schema version.
pub const SCHEMA_VERSION: u32 = 1;

fn default_schema_version() -> u32 {
    SCHEMA_VERSION
}

/// Deserializes an [`acc_core::Harness`], also accepting `"agy"` as an alias
/// for [`Harness::Antigravity`].
fn deserialize_harness<'de, D>(deserializer: D) -> std::result::Result<Harness, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = String::deserialize(deserializer)?;
    match raw.trim().to_ascii_lowercase().as_str() {
        "claude" => Ok(Harness::Claude),
        "codex" => Ok(Harness::Codex),
        "cursor" => Ok(Harness::Cursor),
        "copilot" => Ok(Harness::Copilot),
        "pi" => Ok(Harness::Pi),
        "opencode" => Ok(Harness::Opencode),
        "agy" | "antigravity" => Ok(Harness::Antigravity),
        "vibe" => Ok(Harness::Vibe),
        other => Err(serde::de::Error::custom(format!(
            "unknown harness {other:?} (expected one of: claude, codex, cursor, copilot, pi, opencode, agy, antigravity, vibe)"
        ))),
    }
}

/// Top-level composable workflow specification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Workflow {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Shared defaults inherited by every [`AgentSpec`] unless overridden.
    #[serde(default)]
    pub defaults: AgentDefaults,
    /// Declared workflow inputs (optional defaults and descriptions).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub inputs: BTreeMap<String, InputSpec>,
    /// Root composable node of the workflow.
    pub root: Node,
}

impl Workflow {
    /// Parses a workflow from JSON.
    pub fn from_json(s: &str) -> Result<Self> {
        serde_json::from_str(s).map_err(|e| FlowError::Parse(e.to_string()))
    }

    /// Serializes this workflow as pretty-printed JSON.
    pub fn to_json_pretty(&self) -> Result<String> {
        serde_json::to_string_pretty(self).map_err(|e| FlowError::Parse(e.to_string()))
    }

    /// Parses a workflow from YAML.
    #[cfg(feature = "yaml")]
    pub fn from_yaml(s: &str) -> Result<Self> {
        serde_yaml_ng::from_str(s).map_err(|e| FlowError::Parse(e.to_string()))
    }

    /// Serializes this workflow as YAML.
    #[cfg(feature = "yaml")]
    pub fn to_yaml(&self) -> Result<String> {
        serde_yaml_ng::to_string(self).map_err(|e| FlowError::Parse(e.to_string()))
    }

    /// Parses a workflow from either JSON or YAML, trying JSON first when the
    /// trimmed input starts with `{`, else YAML (when the `yaml` feature is on).
    pub fn from_str_auto(s: &str) -> Result<Self> {
        let trimmed = s.trim_start();
        if trimmed.starts_with('{') {
            return Self::from_json(s);
        }
        #[cfg(feature = "yaml")]
        {
            Self::from_yaml(s)
        }
        #[cfg(not(feature = "yaml"))]
        {
            Self::from_json(s)
        }
    }

    /// Statically validates the workflow structure: schema version, node ids,
    /// template syntax, concurrency bounds, and non-empty prompts/commands.
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(FlowError::Validation(format!(
                "unsupported schema_version {} (expected {SCHEMA_VERSION})",
                self.schema_version
            )));
        }
        if !valid_id(&self.name) {
            return Err(FlowError::Validation(format!(
                "invalid workflow name {:?}: must be 1..=64 ASCII [A-Za-z0-9_-]",
                self.name
            )));
        }
        let mut seen = HashSet::new();
        validate_node(&self.root, &mut seen)
    }
}

/// Declaration of a workflow input parameter.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct InputSpec {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<serde_json::Value>,
    #[serde(default)]
    pub required: bool,
}

/// Defaults inherited by [`AgentSpec`] nodes unless overridden per-step.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AgentDefaults {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<Sandbox>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub require_sandbox: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<Policy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_cap: Option<SpendCap>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_base: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub worktree_fetch: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher: Option<Launcher>,
}

/// Recursive composable workflow node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Node {
    /// Run a single agent session through an ACC harness.
    Agent(Box<AgentSpec>),
    /// Run a POSIX shell command on the target host.
    Shell(ShellSpec),
    /// Run child nodes sequentially, passing outputs downstream.
    Sequence(SequenceSpec),
    /// Static fan-out: run a fixed set of child nodes concurrently.
    Parallel(ParallelSpec),
    /// Dynamic fan-out (swarm): iterate over a JSON array from context and run
    /// `body` for each element concurrently.
    Map(MapSpec),
    /// Pause execution for human or embedder approval.
    Gate(GateSpec),
}

impl Node {
    /// Returns this node's identifier.
    pub fn id(&self) -> &str {
        match self {
            Node::Agent(s) => &s.id,
            Node::Shell(s) => &s.id,
            Node::Sequence(s) => &s.id,
            Node::Parallel(s) => &s.id,
            Node::Map(s) => &s.id,
            Node::Gate(s) => &s.id,
        }
    }

    /// Returns a human-readable kind name.
    pub fn kind_name(&self) -> &'static str {
        match self {
            Node::Agent(_) => "agent",
            Node::Shell(_) => "shell",
            Node::Sequence(_) => "sequence",
            Node::Parallel(_) => "parallel",
            Node::Map(_) => "map",
            Node::Gate(_) => "gate",
        }
    }
}

/// Expected format for a leaf step's output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputFormat {
    /// Free-form text (the agent's final response or shell stdout).
    #[default]
    Text,
    /// Structured JSON extracted from the response (raw, fenced, or balanced).
    Json,
}

/// How an agent step handles its git working directory.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum WorktreeMode {
    /// Run in the workflow's base working directory (or enclosing worktree).
    /// Best for read-only planning, decomposition, and review steps.
    #[default]
    Inherit,
    /// Provision an isolated git worktree (`~/.acc/w/<name>`) for this step.
    Isolated {
        /// Optional explicit worktree name (`[A-Za-z0-9_-]{1,64}`). Auto-generated when `None`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        /// Optional git commit-ish to branch from (defaults to workflow base or `HEAD`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
        /// Optional branch name template (defaults to `acc/<worktree_name>`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        /// Fetch the repository remote before creating the worktree.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        fetch: bool,
    },
}

/// How a `Parallel` or `Map` node integrates isolated worktrees created by its
/// children back into the target repository branch.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MergeStrategy {
    /// Leave child worktrees/branches untouched for manual inspection or a later step.
    #[default]
    None,
    /// Merge each child worktree sequentially (preserving commits).
    Merge,
    /// Squash-merge each child worktree sequentially into the target branch.
    Squash,
}

/// What to do when merging a child worktree hits a git conflict.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictPolicy {
    /// Fail the fan-out node immediately (leaving conflicting branches intact).
    #[default]
    Fail,
    /// Skip the conflicting branch (keep it for manual resolution) and continue merging others.
    Skip,
}

fn default_true() -> bool {
    true
}

/// Specification for a single ACC agent invocation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentSpec {
    pub id: String,
    #[serde(deserialize_with = "deserialize_harness")]
    pub harness: Harness,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Prompt template rendered against the workflow context.
    pub prompt: String,
    /// Optional image attachments sent with the prompt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<Attachment>,
    /// Optional system prompt template appended to the harness's own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launcher: Option<Launcher>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<Sandbox>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub require_sandbox: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub policy: Option<Policy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spend_cap: Option<SpendCap>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ask_for_plan: bool,
    #[serde(default)]
    pub worktree: WorktreeMode,
    #[serde(default)]
    pub output: OutputFormat,
    /// Optional shell verification command run after the agent finishes
    /// (for example `cargo test`). When `verify_fatal` is `true` (default), a
    /// non-zero exit fails the attempt and triggers a retry if `max_retries > 0`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify: Option<String>,
    /// Separate timeout in seconds for `verify` (falls back to `timeout_secs`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_timeout_secs: Option<u64>,
    /// Whether a failing `verify` command fails the step (default `true`).
    /// Set to `false` to record [`crate::engine::VerifyReport`] on
    /// [`crate::engine::NodeOutput::verify`] and let downstream steps inspect it.
    #[serde(default = "default_true")]
    pub verify_fatal: bool,
    /// Extra environment variables exported to the `verify` shell script.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub verify_env: BTreeMap<String, String>,
    /// Optional directory where per-step artifacts (`diff.patch`,
    /// `verify.stdout.log`, `verify.stderr.log`, and `acc/` wire recordings)
    /// are written by [`crate::runner::FlowRunner`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifact_dir: Option<String>,
    /// Number of retries after an initial failure or verification failure.
    #[serde(default)]
    pub max_retries: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub labels: BTreeMap<String, String>,
}

/// Specification for a host-side POSIX shell step.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShellSpec {
    pub id: String,
    /// POSIX shell command template rendered against the workflow context.
    pub command: String,
    #[serde(default)]
    pub output: OutputFormat,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_failure: bool,
}

/// Sequential composition (`A -> B -> C`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SequenceSpec {
    pub id: String,
    pub steps: Vec<Node>,
}

/// Static parallel fan-out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParallelSpec {
    pub id: String,
    pub branches: Vec<Node>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fail_fast: bool,
    #[serde(default)]
    pub merge: MergeStrategy,
    #[serde(default)]
    pub on_conflict: ConflictPolicy,
}

fn default_item_var() -> String {
    "item".to_owned()
}

/// Dynamic fan-out (swarm) over a JSON array in workflow context.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MapSpec {
    pub id: String,
    /// Context path resolving to a JSON array (e.g. `steps.decompose.json.subtasks`).
    pub items_from: String,
    /// Variable name bound for each element (default `"item"`).
    #[serde(default = "default_item_var")]
    pub item_var: String,
    /// Maximum number of concurrent swarm workers (`None` = unlimited).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_concurrency: Option<usize>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub fail_fast: bool,
    /// Any composable node executed once per array element.
    pub body: Box<Node>,
    /// Optional worktree integration strategy after all workers complete.
    #[serde(default)]
    pub merge: MergeStrategy,
    #[serde(default)]
    pub on_conflict: ConflictPolicy,
}

/// Human-in-the-loop or embedder approval checkpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GateSpec {
    pub id: String,
    /// Rendered message displayed to the approver.
    pub prompt: String,
}

/// Checks whether a step/workflow identifier is `[A-Za-z0-9_-]{1,64}`.
pub fn valid_id(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn validate_node(node: &Node, seen: &mut HashSet<String>) -> Result<()> {
    let id = node.id();
    if !valid_id(id) {
        return Err(FlowError::Validation(format!(
            "invalid node id {id:?}: must be 1..=64 ASCII [A-Za-z0-9_-]"
        )));
    }
    if !seen.insert(id.to_owned()) {
        return Err(FlowError::Validation(format!("duplicate node id {id:?}")));
    }

    match node {
        Node::Agent(spec) => {
            if spec.prompt.trim().is_empty() {
                return Err(FlowError::Validation(format!(
                    "agent node {id:?} has an empty prompt"
                )));
            }
            template::referenced_paths(&spec.prompt)?;
            if let Some(sys) = &spec.system_prompt {
                template::referenced_paths(sys)?;
            }
            if let Some(verify) = &spec.verify {
                if verify.trim().is_empty() {
                    return Err(FlowError::Validation(format!(
                        "agent node {id:?} has an empty verify command"
                    )));
                }
                template::referenced_paths(verify)?;
            }
            if let WorktreeMode::Isolated { name, branch, .. } = &spec.worktree {
                if let Some(n) = name
                    && !acc_core::worktree::valid_name(n)
                {
                    return Err(FlowError::Validation(format!(
                        "agent node {id:?} has invalid worktree name {n:?}"
                    )));
                }
                if let Some(br) = branch {
                    template::referenced_paths(br)?;
                }
            }
        }
        Node::Shell(spec) => {
            if spec.command.trim().is_empty() {
                return Err(FlowError::Validation(format!(
                    "shell node {id:?} has an empty command"
                )));
            }
            template::referenced_paths(&spec.command)?;
        }
        Node::Sequence(spec) => {
            if spec.steps.is_empty() {
                return Err(FlowError::Validation(format!(
                    "sequence node {id:?} must contain at least one step"
                )));
            }
            for step in &spec.steps {
                validate_node(step, seen)?;
            }
        }
        Node::Parallel(spec) => {
            if spec.branches.is_empty() {
                return Err(FlowError::Validation(format!(
                    "parallel node {id:?} must contain at least one branch"
                )));
            }
            if spec.max_concurrency == Some(0) {
                return Err(FlowError::Validation(format!(
                    "parallel node {id:?} max_concurrency must be >= 1"
                )));
            }
            for branch in &spec.branches {
                validate_node(branch, seen)?;
            }
        }
        Node::Map(spec) => {
            if spec.items_from.trim().is_empty() {
                return Err(FlowError::Validation(format!(
                    "map node {id:?} requires a non-empty items_from path"
                )));
            }
            if !valid_id(&spec.item_var) {
                return Err(FlowError::Validation(format!(
                    "map node {id:?} has invalid item_var {:?}",
                    spec.item_var
                )));
            }
            if spec.max_concurrency == Some(0) {
                return Err(FlowError::Validation(format!(
                    "map node {id:?} max_concurrency must be >= 1"
                )));
            }
            validate_node(&spec.body, seen)?;
        }
        Node::Gate(spec) => {
            if spec.prompt.trim().is_empty() {
                return Err(FlowError::Validation(format!(
                    "gate node {id:?} has an empty prompt"
                )));
            }
            template::referenced_paths(&spec.prompt)?;
        }
    }
    Ok(())
}
