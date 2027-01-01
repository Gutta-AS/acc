//! Fluent Rust builder / combinator API for composing [`Workflow`]s in code.
//!
//! Because every combinator returns a [`Node`], reusable sub-workflows are just
//! plain Rust functions returning [`Node`]:
//!
//! ```rust
//! use acc_core::Harness;
//! use acc_flow::{MergeStrategy, Node, Workflow};
//!
//! let worker = Node::worktree(
//!     "worker_wt",
//!     Node::retry(
//!         "worker_retry",
//!         1,
//!         Node::sequence(
//!             "worker_seq",
//!             vec![
//!                 Node::agent("worker", Harness::Opencode)
//!                     .model("deepseek/deepseek-chat")
//!                     .prompt("Implement subtask {{item.title}}:\n{{item.prompt}}")
//!                     .build(),
//!                 Node::shell("verify", "cargo test").build(),
//!             ],
//!         ),
//!     ),
//! )
//! .build();
//!
//! let flow = Workflow::builder("plan-decompose-swarm")
//!     .required_input("task", "Feature or fix to implement")
//!     .root(Node::sequence(
//!         "pipeline",
//!         vec![
//!             Node::agent("plan", Harness::Claude)
//!                 .model("claude-opus-4-6")
//!                 .prompt("Create a concrete engineering plan for:\n{{inputs.task}}")
//!                 .build(),
//!             Node::retry(
//!                 "subtasks_retry",
//!                 1,
//!                 Node::agent("subtasks", Harness::Antigravity)
//!                     .model("gemini-3-pro")
//!                     .prompt("Break this plan into JSON subtasks `{\"subtasks\":[{\"id\",\"title\",\"prompt\"}]}`:\n{{steps.plan.text}}")
//!                     .expect_json()
//!                     .build(),
//!             ),
//!             Node::merge(
//!                 "integrate",
//!                 Node::map("swarm", "steps.subtasks.json.subtasks", worker)
//!                     .max_concurrency(4)
//!                     .build(),
//!             )
//!             .strategy(MergeStrategy::Squash)
//!             .build(),
//!         ],
//!     ));
//!
//! assert!(flow.validate().is_ok());
//! ```

use std::collections::BTreeMap;

use acc_core::Harness;
use acc_core::command::Attachment;
use acc_core::harness::Launcher;
use acc_core::policy::Policy;
use acc_core::sandbox::Sandbox;
use acc_core::session::SpendCap;
use serde_json::Value;

use crate::spec::{
    AgentDefaults, AgentSpec, ConflictPolicy, GateSpec, InputSpec, MapSpec, MergeSpec, MergeStrategy, Node,
    OutputFormat, ParallelSpec, RetrySpec, SCHEMA_VERSION, SequenceSpec, ShellSpec, Workflow, WorktreeSpec,
};

impl Workflow {
    /// Starts building a new workflow with the given name (call [`WorkflowBuilder::root`]
    /// to attach the root composable [`Node`]).
    pub fn builder(name: impl Into<String>) -> WorkflowBuilder {
        WorkflowBuilder {
            name: name.into(),
            description: None,
            defaults: AgentDefaults::default(),
            inputs: BTreeMap::new(),
        }
    }
}

/// Fluent builder for [`Workflow`].
#[derive(Debug, Clone)]
pub struct WorkflowBuilder {
    name: String,
    description: Option<String>,
    defaults: AgentDefaults,
    inputs: BTreeMap<String, InputSpec>,
}

impl WorkflowBuilder {
    #[must_use]
    pub fn description(mut self, description: impl Into<String>) -> Self {
        self.description = Some(description.into());
        self
    }

    #[must_use]
    pub fn defaults(mut self, defaults: AgentDefaults) -> Self {
        self.defaults = defaults;
        self
    }

    #[must_use]
    pub fn required_input(mut self, name: impl Into<String>, description: impl Into<String>) -> Self {
        self.inputs.insert(
            name.into(),
            InputSpec {
                description: Some(description.into()),
                default: None,
                required: true,
            },
        );
        self
    }

    #[must_use]
    pub fn optional_input(
        mut self,
        name: impl Into<String>,
        description: impl Into<String>,
        default: Value,
    ) -> Self {
        self.inputs.insert(
            name.into(),
            InputSpec {
                description: Some(description.into()),
                default: Some(default),
                required: false,
            },
        );
        self
    }

    /// Finishes the workflow by attaching its root [`Node`].
    pub fn root(self, root: Node) -> Workflow {
        Workflow {
            schema_version: SCHEMA_VERSION,
            name: self.name,
            description: self.description,
            defaults: self.defaults,
            inputs: self.inputs,
            root,
        }
    }
}

impl AgentDefaults {
    #[must_use]
    pub fn permission(mut self, permission: impl Into<String>) -> Self {
        self.permission = Some(permission.into());
        self
    }

    #[must_use]
    pub fn sandbox(mut self, sandbox: Sandbox) -> Self {
        self.sandbox = Some(sandbox);
        self
    }

    #[must_use]
    pub fn require_sandbox(mut self, required: bool) -> Self {
        self.require_sandbox = required;
        self
    }

    #[must_use]
    pub fn policy(mut self, policy: Policy) -> Self {
        self.policy = Some(policy);
        self
    }

    #[must_use]
    pub fn spend_cap(mut self, cap: SpendCap) -> Self {
        self.spend_cap = Some(cap);
        self
    }

    #[must_use]
    pub fn timeout_secs(mut self, secs: u64) -> Self {
        self.timeout_secs = Some(secs);
        self
    }

    #[must_use]
    pub fn worktree_base(mut self, base: impl Into<String>) -> Self {
        self.worktree_base = Some(base.into());
        self
    }

    #[must_use]
    pub fn worktree_fetch(mut self, fetch: bool) -> Self {
        self.worktree_fetch = fetch;
        self
    }
}

impl Node {
    /// Starts building an [`Node::Agent`] leaf.
    pub fn agent(id: impl Into<String>, harness: Harness) -> AgentBuilder {
        AgentBuilder {
            spec: AgentSpec {
                id: id.into(),
                harness,
                model: None,
                prompt: String::new(),
                attachments: Vec::new(),
                system_prompt: None,
                permission: None,
                agent: None,
                account: None,
                launcher: None,
                sandbox: None,
                require_sandbox: None,
                policy: None,
                spend_cap: None,
                ask_for_plan: false,
                output: OutputFormat::Text,
                timeout_secs: None,
                labels: BTreeMap::new(),
            },
        }
    }

    /// Starts building a [`Node::Shell`] leaf.
    pub fn shell(id: impl Into<String>, command: impl Into<String>) -> ShellBuilder {
        ShellBuilder {
            spec: ShellSpec {
                id: id.into(),
                command: command.into(),
                env: BTreeMap::new(),
                output: OutputFormat::Text,
                timeout_secs: None,
                allow_failure: false,
            },
        }
    }

    /// Wraps any `body` node in an isolated git worktree (captures diff on completion).
    pub fn worktree(id: impl Into<String>, body: Node) -> WorktreeBuilder {
        WorktreeBuilder {
            spec: WorktreeSpec {
                id: id.into(),
                name: None,
                base: None,
                branch: None,
                fetch: false,
                body: Box::new(body),
            },
        }
    }

    /// Wraps any `body` node with up to `max_retries` automatic retries on failure.
    pub fn retry(id: impl Into<String>, max_retries: u32, body: Node) -> Node {
        Node::Retry(RetrySpec {
            id: id.into(),
            max_retries,
            body: Box::new(body),
        })
    }

    /// Wraps any `body` node and merges all isolated git worktrees it produces.
    pub fn merge(id: impl Into<String>, body: Node) -> MergeBuilder {
        MergeBuilder {
            spec: MergeSpec {
                id: id.into(),
                strategy: MergeStrategy::Merge,
                on_conflict: ConflictPolicy::Fail,
                body: Box::new(body),
            },
        }
    }

    /// Sequential composition: runs `steps` in order.
    pub fn sequence(id: impl Into<String>, steps: Vec<Node>) -> Node {
        Node::Sequence(SequenceSpec { id: id.into(), steps })
    }

    /// Static parallel fan-out builder.
    pub fn parallel(id: impl Into<String>, branches: Vec<Node>) -> ParallelBuilder {
        ParallelBuilder {
            spec: ParallelSpec {
                id: id.into(),
                branches,
                max_concurrency: None,
                fail_fast: false,
            },
        }
    }

    /// Dynamic fan-out (swarm) builder over a JSON array at `items_from`.
    pub fn map(id: impl Into<String>, items_from: impl Into<String>, body: Node) -> MapBuilder {
        MapBuilder {
            spec: MapSpec {
                id: id.into(),
                items_from: items_from.into(),
                item_var: "item".to_owned(),
                max_concurrency: None,
                fail_fast: false,
                body: Box::new(body),
            },
        }
    }

    /// Human/embedder approval gate.
    pub fn gate(id: impl Into<String>, prompt: impl Into<String>) -> Node {
        Node::Gate(GateSpec {
            id: id.into(),
            prompt: prompt.into(),
        })
    }
}

/// Fluent builder for [`Node::Agent`].
#[derive(Debug, Clone)]
pub struct AgentBuilder {
    spec: AgentSpec,
}

impl AgentBuilder {
    #[must_use]
    pub fn model(mut self, model: impl Into<String>) -> Self {
        self.spec.model = Some(model.into());
        self
    }

    #[must_use]
    pub fn prompt(mut self, prompt: impl Into<String>) -> Self {
        self.spec.prompt = prompt.into();
        self
    }

    #[must_use]
    pub fn attachments(mut self, attachments: Vec<Attachment>) -> Self {
        self.spec.attachments = attachments;
        self
    }

    #[must_use]
    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.spec.system_prompt = Some(prompt.into());
        self
    }

    #[must_use]
    pub fn permission(mut self, permission: impl Into<String>) -> Self {
        self.spec.permission = Some(permission.into());
        self
    }

    #[must_use]
    pub fn agent_persona(mut self, agent: impl Into<String>) -> Self {
        self.spec.agent = Some(agent.into());
        self
    }

    #[must_use]
    pub fn account(mut self, account: impl Into<String>) -> Self {
        self.spec.account = Some(account.into());
        self
    }

    #[must_use]
    pub fn launcher(mut self, launcher: Launcher) -> Self {
        self.spec.launcher = Some(launcher);
        self
    }

    #[must_use]
    pub fn sandbox(mut self, sandbox: Sandbox) -> Self {
        self.spec.sandbox = Some(sandbox);
        self
    }

    #[must_use]
    pub fn require_sandbox(mut self, required: bool) -> Self {
        self.spec.require_sandbox = Some(required);
        self
    }

    #[must_use]
    pub fn policy(mut self, policy: Policy) -> Self {
        self.spec.policy = Some(policy);
        self
    }

    #[must_use]
    pub fn spend_cap(mut self, cap: SpendCap) -> Self {
        self.spec.spend_cap = Some(cap);
        self
    }

    #[must_use]
    pub fn ask_for_plan(mut self, ask: bool) -> Self {
        self.spec.ask_for_plan = ask;
        self
    }

    /// Require and extract valid JSON from the agent's response.
    #[must_use]
    pub fn expect_json(mut self) -> Self {
        self.spec.output = OutputFormat::Json;
        self
    }

    #[must_use]
    pub fn timeout_secs(mut self, secs: u64) -> Self {
        self.spec.timeout_secs = Some(secs);
        self
    }

    #[must_use]
    pub fn label(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.spec.labels.insert(k.into(), v.into());
        self
    }

    pub fn build(self) -> Node {
        Node::Agent(Box::new(self.spec))
    }
}

/// Fluent builder for [`Node::Shell`].
#[derive(Debug, Clone)]
pub struct ShellBuilder {
    spec: ShellSpec,
}

impl ShellBuilder {
    #[must_use]
    pub fn env(mut self, k: impl Into<String>, v: impl Into<String>) -> Self {
        self.spec.env.insert(k.into(), v.into());
        self
    }

    #[must_use]
    pub fn expect_json(mut self) -> Self {
        self.spec.output = OutputFormat::Json;
        self
    }

    #[must_use]
    pub fn timeout_secs(mut self, secs: u64) -> Self {
        self.spec.timeout_secs = Some(secs);
        self
    }

    #[must_use]
    pub fn allow_failure(mut self, allow: bool) -> Self {
        self.spec.allow_failure = allow;
        self
    }

    pub fn build(self) -> Node {
        Node::Shell(self.spec)
    }
}

/// Fluent builder for [`Node::Worktree`].
#[derive(Debug, Clone)]
pub struct WorktreeBuilder {
    spec: WorktreeSpec,
}

impl WorktreeBuilder {
    #[must_use]
    pub fn name(mut self, name: impl Into<String>) -> Self {
        self.spec.name = Some(name.into());
        self
    }

    #[must_use]
    pub fn base(mut self, base: impl Into<String>) -> Self {
        self.spec.base = Some(base.into());
        self
    }

    #[must_use]
    pub fn branch(mut self, branch: impl Into<String>) -> Self {
        self.spec.branch = Some(branch.into());
        self
    }

    #[must_use]
    pub fn fetch(mut self, fetch: bool) -> Self {
        self.spec.fetch = fetch;
        self
    }

    pub fn build(self) -> Node {
        Node::Worktree(self.spec)
    }
}

/// Fluent builder for [`Node::Merge`].
#[derive(Debug, Clone)]
pub struct MergeBuilder {
    spec: MergeSpec,
}

impl MergeBuilder {
    #[must_use]
    pub fn strategy(mut self, strategy: MergeStrategy) -> Self {
        self.spec.strategy = strategy;
        self
    }

    #[must_use]
    pub fn on_conflict(mut self, policy: ConflictPolicy) -> Self {
        self.spec.on_conflict = policy;
        self
    }

    pub fn build(self) -> Node {
        Node::Merge(self.spec)
    }
}

/// Fluent builder for [`Node::Parallel`].
#[derive(Debug, Clone)]
pub struct ParallelBuilder {
    spec: ParallelSpec,
}

impl ParallelBuilder {
    #[must_use]
    pub fn max_concurrency(mut self, n: usize) -> Self {
        self.spec.max_concurrency = Some(n);
        self
    }

    #[must_use]
    pub fn fail_fast(mut self, fail_fast: bool) -> Self {
        self.spec.fail_fast = fail_fast;
        self
    }

    pub fn build(self) -> Node {
        Node::Parallel(self.spec)
    }
}

/// Fluent builder for [`Node::Map`].
#[derive(Debug, Clone)]
pub struct MapBuilder {
    spec: MapSpec,
}

impl MapBuilder {
    #[must_use]
    pub fn item_var(mut self, name: impl Into<String>) -> Self {
        self.spec.item_var = name.into();
        self
    }

    #[must_use]
    pub fn max_concurrency(mut self, n: usize) -> Self {
        self.spec.max_concurrency = Some(n);
        self
    }

    #[must_use]
    pub fn fail_fast(mut self, fail_fast: bool) -> Self {
        self.spec.fail_fast = fail_fast;
        self
    }

    pub fn build(self) -> Node {
        Node::Map(self.spec)
    }
}
