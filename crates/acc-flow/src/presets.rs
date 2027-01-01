//! Reusable, composable workflow presets built strictly from [`Node`] bricks.
//!
//! Every preset is a plain Rust function combining the core LEGO bricks
//! (`Agent`, `Shell`, `Worktree`, `Retry`, `Sequence`, `Parallel`, `Map`, `Gate`).

use std::collections::BTreeMap;

use acc_core::Harness;
use acc_core::command::Attachment;
use acc_core::harness::Launcher;
use acc_core::sandbox::Sandbox;
use serde_json::json;

use crate::spec::{AgentDefaults, ConflictPolicy, MergeStrategy, Node, Workflow};

/// Classic heterogeneous pipeline composed from pure LEGO bricks:
///
/// 1. **Plan** (`claude`, e.g. `claude-opus-4-6`): inspect the repo and write a plan.
/// 2. **Decompose** (`Retry(Agent(agy))`): produce a JSON list of subtasks.
/// 3. **Gate** (`approve_subtasks`): pause for human approval.
/// 4. **Swarm** (`Map` over subtasks of `Worktree(Retry(Sequence([Agent(deepseek), Shell(verify)])))`):
///    each worker runs in its own isolated git worktree, verifies with a shell
///    command, retries in the same worktree if tests fail, and squash-merges.
/// 5. **Review** (`claude`): review the combined diff.
pub fn plan_decompose_swarm() -> Workflow {
    let worker_body = Node::sequence(
        "worker_step",
        vec![
            Node::agent("worker", Harness::Opencode)
                .model("deepseek/deepseek-chat")
                .prompt(
                    "You are implementing one focused subtask from a larger engineering plan.\n\n\
                     Overall task:\n{{inputs.task}}\n\n\
                     Subtask #{{item_index}} — {{item.title}}:\n{{item.prompt}}\n\n\
                     Files in scope: {{item.files?}}\n\n\
                     Make clean, minimal changes only for this subtask and summarize what you changed.",
                )
                .build(),
            Node::shell("verify", "{{inputs.verify}}").build(),
        ],
    );

    let worker = Node::worktree("worker_wt", Node::retry("worker_retry", 1, worker_body)).build();

    let swarm = Node::merge(
        "merge_swarm",
        Node::map("swarm", "steps.decompose.json.subtasks", worker)
            .max_concurrency(4)
            .build(),
    )
    .strategy(MergeStrategy::Squash)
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
            Node::retry(
                "decompose_retry",
                1,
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
                    .build(),
            ),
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
    pub launcher: Option<Launcher>,
    pub worktree_name: Option<String>,
    pub verify_env: BTreeMap<String, String>,
    pub labels: BTreeMap<String, String>,
}

/// Composable `Node::Parallel` primitive for racing multiple `(harness, model)`
/// competitors on the same prompt.
///
/// Built strictly by composing [`Node::Worktree`], [`Node::Sequence`],
/// [`Node::Agent`], and [`Node::Shell`]:
/// - Agent step id: `<id>`
/// - Optional verify shell step id: `<id>__verify` (non-fatal so results are recorded)
/// - Optional worktree wrapper id: `<id>__wt`
#[allow(clippy::too_many_arguments)]
pub fn race(
    id: impl Into<String>,
    competitors: Vec<RaceCompetitor>,
    prompt: impl Into<String>,
    system_prompt: Option<String>,
    attachments: Vec<Attachment>,
    ask_for_plan: bool,
    use_worktree: bool,
    worktree_base: Option<String>,
    worktree_fetch: bool,
    verify: Option<(String, u64)>,
    concurrency: usize,
) -> Node {
    let prompt = prompt.into();
    let branches: Vec<Node> = competitors
        .into_iter()
        .map(|c| {
            let cid = c.id.clone();
            let mut agent_b = Node::agent(&cid, c.harness)
                .prompt(prompt.clone())
                .attachments(attachments.clone())
                .ask_for_plan(ask_for_plan);
            if let Some(m) = c.model {
                agent_b = agent_b.model(m);
            }
            if let Some(p) = c.permission {
                agent_b = agent_b.permission(p);
            }
            if let Some(a) = c.agent {
                agent_b = agent_b.agent_persona(a);
            }
            if let Some(acc) = c.account {
                agent_b = agent_b.account(acc);
            }
            if let Some(l) = c.launcher {
                agent_b = agent_b.launcher(l);
            }
            if let Some(sys) = system_prompt.clone() {
                agent_b = agent_b.system_prompt(sys);
            }
            for (k, v) in c.labels {
                agent_b = agent_b.label(k, v);
            }
            let agent_node = agent_b.build();

            let inner = if let Some((cmd, timeout)) = &verify {
                let mut sh = Node::shell(format!("{cid}__verify"), cmd.clone())
                    .timeout_secs(*timeout)
                    .allow_failure(true);
                for (k, v) in c.verify_env {
                    sh = sh.env(k, v);
                }
                Node::sequence(format!("{cid}__seq"), vec![agent_node, sh.build()])
            } else {
                agent_node
            };

            if use_worktree {
                let mut wt = Node::worktree(format!("{cid}__wt"), inner).fetch(worktree_fetch);
                if let Some(name) = c.worktree_name {
                    wt = wt.name(name);
                }
                if let Some(base) = worktree_base.clone() {
                    wt = wt.base(base);
                }
                wt.build()
            } else {
                inner
            }
        })
        .collect();

    Node::parallel(id, branches)
        .max_concurrency(concurrency.max(1))
        .fail_fast(false)
        .build()
}
