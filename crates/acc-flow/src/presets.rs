//! Reusable, composable workflow presets.
//!
//! Each helper returns a plain [`Workflow`] (or [`Node`]) that you can inspect,
//! serialize to YAML/JSON, customize, or nest inside larger workflows.

use acc_core::Harness;
use acc_core::sandbox::Sandbox;
use serde_json::json;

use crate::spec::{AgentDefaults, ConflictPolicy, MergeStrategy, Node, Workflow};

/// Classic three-stage heterogeneous pipeline:
///
/// 1. **Plan** (`claude`, e.g. `claude-opus-4-6`): inspect the repository and
///    write an architectural plan for `{{inputs.task}}`.
/// 2. **Decompose** (`agy` / Antigravity, e.g. Gemini): convert the plan into
///    a structured JSON list of independent subtasks (`{"subtasks": [...]}`).
/// 3. **Implement swarm** (`opencode`, e.g. DeepSeek): dynamically fan out one
///    isolated-worktree worker per subtask with bounded concurrency, optional
///    verification, and sequential squash-merge back into the repository.
pub fn plan_decompose_swarm() -> Workflow {
    let worker = Node::agent("worker", Harness::Opencode)
        .model("deepseek/deepseek-chat")
        .isolated_worktree()
        .prompt(
            "You are implementing one focused subtask from a larger engineering plan.\n\n\
             Overall task:\n{{inputs.task}}\n\n\
             Subtask #{{item_index}} — {{item.title}}:\n{{item.prompt}}\n\n\
             Files in scope: {{item.files?}}\n\n\
             Make clean, minimal changes only for this subtask and summarize what you changed.",
        )
        .verify("{{inputs.verify}}")
        .max_retries(1)
        .build();

    let swarm = Node::map("swarm", "steps.decompose.json.subtasks", worker)
        .max_concurrency(4)
        .merge(MergeStrategy::Squash)
        .on_conflict(ConflictPolicy::Fail)
        .build();

    let pipeline = Node::sequence(
        "pipeline",
        vec![
            Node::agent("plan", Harness::Claude)
                .model("claude-opus-4-6")
                .system_prompt(
                    "You are a senior architect. Inspect the codebase and produce a crisp, \
                     concrete engineering plan. Do not edit files.",
                )
                .prompt("Plan how to accomplish the following task:\n\n{{inputs.task}}")
                .build(),
            Node::agent("decompose", Harness::Antigravity)
                .model("gemini-3-pro")
                .system_prompt(
                    "You decompose engineering plans into independent, parallelizable subtasks \
                     with non-overlapping file ownership whenever possible. Respond ONLY with valid JSON.",
                )
                .prompt(
                    "Turn the following plan into a JSON object of the form:\n\
                     ```json\n\
                     {\"subtasks\": [{\"id\": \"short-slug\", \"title\": \"...\", \"files\": [\"...\"], \"prompt\": \"detailed implementation instructions\"}]}\n\
                     ```\n\n\
                     Plan:\n{{steps.plan.text}}",
                )
                .expect_json()
                .max_retries(1)
                .build(),
            Node::gate(
                "approve_subtasks",
                "Subtasks proposed by Gemini:\n\n{{steps.decompose.json.subtasks}}\n\nProceed with worker swarm?",
            ),
            swarm,
            Node::agent("review", Harness::Claude)
                .model("claude-sonnet-4-6")
                .prompt(
                    "All swarm workers completed and merged their changes.\n\n\
                     Worker summaries:\n{{steps.swarm.text}}\n\n\
                     Review the combined diff (`git diff`) for consistency, edge cases, and missing tests.",
                )
                .build(),
        ],
    );

    Workflow::builder("plan-decompose-swarm")
        .description("Claude plans -> Antigravity/Gemini decomposes subtasks -> DeepSeek swarm implements -> Claude reviews")
        .defaults(AgentDefaults::default().sandbox(Sandbox::default()).timeout_secs(600))
        .required_input("task", "The feature, refactor, or bugfix to plan and implement")
        .optional_input("verify", "Shell command to verify each worker's worktree", json!("true"))
        .root(pipeline)
}

/// Parallel multi-model review synthesized by a judge agent.
pub fn parallel_review_synthesize() -> Workflow {
    let reviews = Node::parallel(
        "reviewers",
        vec![
            Node::agent("claude_review", Harness::Claude)
                .model("claude-opus-4-6")
                .prompt("Review the current changes for architectural and correctness issues:\n{{inputs.focus}}")
                .build(),
            Node::agent("codex_review", Harness::Codex)
                .prompt("Review the current changes for bugs, edge cases, and security issues:\n{{inputs.focus}}")
                .build(),
            Node::agent("gemini_review", Harness::Antigravity)
                .prompt("Review the current changes for clarity, performance, and test coverage:\n{{inputs.focus}}")
                .build(),
        ],
    )
    .max_concurrency(3)
    .build();

    let synth = Node::agent("synthesize", Harness::Claude)
        .prompt(
            "Synthesize these three independent code reviews into one prioritized action list:\n\n\
             {{steps.reviewers.text}}",
        )
        .build();

    Workflow::builder("parallel-review")
        .description("Fan out code review across Claude, Codex, and Antigravity, then synthesize")
        .defaults(AgentDefaults::default().timeout_secs(300))
        .optional_input(
            "focus",
            "Area or diff to focus the review on",
            json!("HEAD~1..HEAD"),
        )
        .root(Node::sequence("pipeline", vec![reviews, synth]))
}

/// Composable competitor spec for [`race`].
#[derive(Debug, Clone)]
pub struct RaceCompetitor {
    pub id: String,
    pub harness: Harness,
    pub model: Option<String>,
    pub permission: Option<String>,
    pub agent: Option<String>,
    pub account: Option<String>,
    pub launcher: Option<acc_core::harness::Launcher>,
    pub worktree_name: Option<String>,
    pub artifact_dir: Option<String>,
    pub verify_env: std::collections::BTreeMap<String, String>,
    pub labels: std::collections::BTreeMap<String, String>,
}

/// Composable `Node::Parallel` primitive for racing multiple `(harness, model)`
/// competitors on the same prompt.
///
/// Because this returns a plain [`Node`], it powers `acc race` directly **and**
/// can be embedded inside larger workflows (for example
/// `plan -> presets::race(...) -> judge -> merge`).
#[allow(clippy::too_many_arguments)]
pub fn race(
    id: impl Into<String>,
    competitors: Vec<RaceCompetitor>,
    prompt: impl Into<String>,
    system_prompt: Option<String>,
    attachments: Vec<acc_core::command::Attachment>,
    ask_for_plan: bool,
    use_worktree: bool,
    worktree_base: Option<String>,
    worktree_fetch: bool,
    verify: Option<String>,
    concurrency: usize,
) -> Node {
    let prompt = prompt.into();
    let branches: Vec<Node> = competitors
        .into_iter()
        .map(|c| {
            let mut b = Node::agent(c.id, c.harness)
                .prompt(prompt.clone())
                .attachments(attachments.clone())
                .ask_for_plan(ask_for_plan)
                .verify_fatal(false);
            if let Some(m) = c.model {
                b = b.model(m);
            }
            if let Some(p) = c.permission {
                b = b.permission(p);
            }
            if let Some(a) = c.agent {
                b = b.agent_persona(a);
            }
            if let Some(acc) = c.account {
                b = b.account(acc);
            }
            if let Some(l) = c.launcher {
                b = b.launcher(l);
            }
            if let Some(sys) = system_prompt.clone() {
                b = b.system_prompt(sys);
            }
            if use_worktree {
                b = b.isolated_worktree_with(c.worktree_name, worktree_base.clone(), None, worktree_fetch);
            }
            if let Some(v) = verify.clone() {
                b = b.verify(v);
            }
            if let Some(dir) = c.artifact_dir {
                b = b.artifact_dir(dir);
            }
            for (k, v) in c.verify_env {
                b = b.verify_env(k, v);
            }
            for (k, v) in c.labels {
                b = b.label(k, v);
            }
            b.build()
        })
        .collect();

    Node::parallel(id, branches)
        .max_concurrency(concurrency.max(1))
        .fail_fast(false)
        .build()
}
