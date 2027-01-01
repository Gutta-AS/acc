//! Pure sans-IO evaluation functions for [`crate::FlowEngine`]: node
//! instantiation, polling, completion, context propagation, output aggregation,
//! and trace extraction.

use std::collections::{BTreeMap, HashSet};

use serde_json::{Map as JsonMap, Value, json};

use crate::error::FlowError;
use crate::extract::extract_json;
use crate::spec::{AgentDefaults, ConflictPolicy, Node, OutputFormat};
use crate::template;

use super::types::{
    Action, AgentFailureKind, AgentTask, DiffTask, ExecKind, ExecNode, GateTask, MergeTask, NodeOutput,
    NodeStatus, NodeTrace, ShellTask, TaskOutcome, WorktreeRef, WorktreeTask,
};

pub(super) struct EngineEnv<'a> {
    pub run_id: &'a str,
    pub defaults: &'a AgentDefaults,
    pub inputs: &'a BTreeMap<String, Value>,
    pub trace_context: &'a BTreeMap<String, String>,
    pub now_ms: Option<u64>,
}

fn stamp_timing(node: &mut ExecNode, now_ms: Option<u64>) {
    let Some(now) = now_ms else {
        return;
    };
    if node.status != NodeStatus::Pending && node.started_at_ms.is_none() {
        node.started_at_ms = Some(now);
    }
    if node.status.is_terminal() && node.finished_at_ms.is_none() {
        node.finished_at_ms = Some(now);
    }
}

pub(super) fn instantiate_node(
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
        Node::Merge(spec) => {
            let child = instantiate_node(
                &spec.body,
                format!("{instance_id}/{}", spec.body.id()),
                local_bindings.clone(),
                inherited_worktree.clone(),
                inherited_steps.clone(),
                prev_output.clone(),
            );
            ExecKind::Merge {
                spec: Box::new(spec.clone()),
                child: Box::new(child),
                active_merge_task_id: None,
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
            }
        }
        Node::Map(spec) => ExecKind::Map {
            spec: Box::new(spec.clone()),
            expanded: false,
            children: Vec::new(),
        },
    };

    ExecNode {
        instance_id,
        logical_id,
        status: NodeStatus::Pending,
        started_at_ms: None,
        finished_at_ms: None,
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

pub(super) fn poll_node(node: &mut ExecNode, env: &EngineEnv<'_>, seq: &mut u64, actions: &mut Vec<Action>) {
    poll_node_inner(node, env, seq, actions);
    stamp_timing(node, env.now_ms);
}

fn poll_node_inner(node: &mut ExecNode, env: &EngineEnv<'_>, seq: &mut u64, actions: &mut Vec<Action>) {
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
            let mut labels = env.trace_context.clone();
            labels.extend(spec.labels.clone());
            labels.insert("acc.flow.run".to_owned(), env.run_id.to_owned());
            labels.insert("acc.flow.step".to_owned(), instance_id.clone());
            labels.insert("acc.flow.task".to_owned(), task_id.clone());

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
            if let Some(wt) = worktree.clone()
                && !out.worktrees.iter().any(|w| w.name == wt.name)
            {
                out.worktrees.push(wt);
            }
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

        ExecKind::Merge {
            spec,
            child,
            active_merge_task_id,
        } => {
            if active_merge_task_id.is_some() {
                return;
            }
            if !child.status.is_terminal() {
                if child.status == NodeStatus::Pending {
                    propagate_context(
                        child,
                        &inherited_steps,
                        prev_output.as_ref(),
                        inherited_worktree.as_ref(),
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

            if let NodeStatus::Failed { error } = &child.status {
                node.output = child.output.clone();
                node.status = NodeStatus::Failed { error: error.clone() };
                return;
            }

            let worktrees = child
                .output
                .as_ref()
                .map(NodeOutput::all_worktrees)
                .unwrap_or_default();
            if !worktrees.is_empty() {
                let task_id = next_id(seq, "merge");
                *active_merge_task_id = Some(task_id.clone());
                node.status = NodeStatus::Merging;
                actions.push(Action::MergeWorktrees(MergeTask {
                    task_id,
                    instance_id,
                    step_id: logical_id,
                    worktrees,
                    strategy: spec.strategy,
                    on_conflict: spec.on_conflict,
                }));
                return;
            }

            node.output = child.output.clone();
            node.status = NodeStatus::Completed;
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
                    let mut out = children.last().and_then(|c| c.output.clone()).unwrap_or_default();
                    let all_wts = collect_child_worktrees(children);
                    if !all_wts.is_empty() {
                        out.worktrees = all_wts;
                    }
                    node.output = Some(out);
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
        } => {
            node.status = NodeStatus::Running;
            poll_fanout(children, *max_concurrency, *fail_fast, env, seq, actions);

            if children.iter().any(|c| c.status == NodeStatus::WaitingGate) {
                node.status = NodeStatus::WaitingGate;
            }
            if children.iter().all(|c| c.status.is_terminal()) {
                node.output = Some(aggregate_parallel_output(children));
                if let Some(err) = first_failure(children) {
                    node.status = NodeStatus::Failed { error: err };
                } else {
                    node.status = NodeStatus::Completed;
                }
            }
        }

        ExecKind::Map {
            spec,
            expanded,
            children,
        } => {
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

            poll_fanout(children, spec.max_concurrency, spec.fail_fast, env, seq, actions);

            if children.iter().any(|c| c.status == NodeStatus::WaitingGate) {
                node.status = NodeStatus::WaitingGate;
            }
            if children.iter().all(|c| c.status.is_terminal()) {
                node.output = Some(aggregate_map_output(children));
                if let Some(err) = first_failure(children) {
                    node.status = NodeStatus::Failed { error: err };
                } else {
                    node.status = NodeStatus::Completed;
                }
            }
        }
    }
}

/// Shared bounded-concurrency fan-out scheduler used by both `Parallel` and `Map`.
fn poll_fanout(
    children: &mut [ExecNode],
    max_concurrency: Option<usize>,
    fail_fast: bool,
    env: &EngineEnv<'_>,
    seq: &mut u64,
    actions: &mut Vec<Action>,
) {
    for child in children.iter_mut() {
        if child.status.is_active() {
            poll_node(child, env, seq, actions);
        }
    }

    let failed_err = first_failure(children);
    if fail_fast && failed_err.is_some() {
        for c in children.iter_mut() {
            if c.status == NodeStatus::Pending {
                c.status = NodeStatus::Skipped;
            }
        }
        return;
    }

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

pub(super) fn complete_node(
    node: &mut ExecNode,
    task_id: &str,
    outcome: &TaskOutcome,
    now_ms: Option<u64>,
) -> bool {
    let handled = complete_node_inner(node, task_id, outcome, now_ms);
    if handled {
        stamp_timing(node, now_ms);
    }
    handled
}

fn complete_node_inner(
    node: &mut ExecNode,
    task_id: &str,
    outcome: &TaskOutcome,
    now_ms: Option<u64>,
) -> bool {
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
            complete_node(child, task_id, outcome, now_ms)
        }

        ExecKind::Retry { child, .. } => complete_node(child, task_id, outcome, now_ms),

        ExecKind::Merge {
            spec,
            child,
            active_merge_task_id,
        } => {
            if active_merge_task_id.as_deref() == Some(task_id) {
                *active_merge_task_id = None;
                return match outcome {
                    TaskOutcome::MergeCompleted {
                        merged,
                        skipped,
                        error,
                    } => {
                        if let Some(err) = error
                            && spec.on_conflict == ConflictPolicy::Fail
                        {
                            node.status = NodeStatus::Failed {
                                error: format!("worktree merge failed: {err}"),
                            };
                            return true;
                        }
                        let mut out = child.output.clone().unwrap_or_default();
                        if let Some(Value::Object(ref mut obj)) = out.json {
                            obj.insert(
                                "_merge".to_owned(),
                                json!({ "merged": merged, "skipped": skipped }),
                            );
                        }
                        node.output = Some(out);
                        node.status = NodeStatus::Completed;
                        true
                    }
                    _ => {
                        node.status = NodeStatus::Failed {
                            error: "mismatched task outcome for merge task".to_owned(),
                        };
                        true
                    }
                };
            }
            complete_node(child, task_id, outcome, now_ms)
        }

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

        ExecKind::Sequence { children, .. }
        | ExecKind::Parallel { children, .. }
        | ExecKind::Map { children, .. } => {
            for child in children.iter_mut() {
                if complete_node(child, task_id, outcome, now_ms) {
                    return true;
                }
            }
            false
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
        ExecKind::Worktree { child, .. } | ExecKind::Retry { child, .. } | ExecKind::Merge { child, .. } => {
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
        ExecKind::Worktree { child, .. } | ExecKind::Retry { child, .. } | ExecKind::Merge { child, .. } => {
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
    let mut seen = HashSet::new();
    for child in children {
        if let Some(output) = child.output.as_ref() {
            for wt in output.all_worktrees() {
                if seen.insert(wt.name.clone()) {
                    out.push(wt);
                }
            }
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
        worktrees: collect_child_worktrees(children),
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
        worktrees: collect_child_worktrees(children),
        ..NodeOutput::default()
    }
}

pub(super) fn has_waiting_gate(node: &ExecNode) -> bool {
    if node.status == NodeStatus::WaitingGate {
        return true;
    }
    match &node.kind {
        ExecKind::Worktree { child, .. } | ExecKind::Retry { child, .. } | ExecKind::Merge { child, .. } => {
            has_waiting_gate(child)
        }
        ExecKind::Sequence { children, .. }
        | ExecKind::Parallel { children, .. }
        | ExecKind::Map { children, .. } => children.iter().any(has_waiting_gate),
        ExecKind::Agent { .. } | ExecKind::Shell { .. } | ExecKind::Gate { .. } => false,
    }
}

pub(super) fn collect_traces(node: &ExecNode, parent_instance_id: Option<&str>, out: &mut Vec<NodeTrace>) {
    let (kind, attempts, failure_kind) = match &node.kind {
        ExecKind::Agent { failure_kind, .. } => ("agent", 1, *failure_kind),
        ExecKind::Shell { .. } => ("shell", 1, None),
        ExecKind::Worktree { .. } => ("worktree", 1, None),
        ExecKind::Retry { attempt, .. } => ("retry", *attempt, None),
        ExecKind::Merge { .. } => ("merge", 1, None),
        ExecKind::Gate { .. } => ("gate", 1, None),
        ExecKind::Sequence { .. } => ("sequence", 1, None),
        ExecKind::Parallel { .. } => ("parallel", 1, None),
        ExecKind::Map { .. } => ("map", 1, None),
    };
    out.push(NodeTrace {
        instance_id: node.instance_id.clone(),
        parent_instance_id: parent_instance_id.map(str::to_owned),
        logical_id: node.logical_id.clone(),
        kind: kind.to_owned(),
        status: node.status.clone(),
        failure_kind,
        attempts,
        started_at_ms: node.started_at_ms,
        finished_at_ms: node.finished_at_ms,
        output: node.output.clone(),
    });
    let parent = Some(node.instance_id.as_str());
    match &node.kind {
        ExecKind::Worktree { child, .. } | ExecKind::Retry { child, .. } | ExecKind::Merge { child, .. } => {
            collect_traces(child, parent, out);
        }
        ExecKind::Sequence { children, .. }
        | ExecKind::Parallel { children, .. }
        | ExecKind::Map { children, .. } => {
            for child in children {
                collect_traces(child, parent, out);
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
