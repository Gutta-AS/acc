//! Node polling and bounded-concurrency fan-out scheduling for [`crate::FlowEngine`].

use std::collections::BTreeMap;

use serde_json::{Map as JsonMap, Value, json};

use crate::error::FlowError;
use crate::template;

use super::super::types::{
    Action, AgentTask, DiffTask, ExecKind, ExecNode, GateTask, MergeTask, NodeOutput, NodeStatus, ShellTask,
    WorktreeTask,
};
use super::{
    EngineEnv, aggregate_map_output, aggregate_parallel_output, build_context, collect_child_worktrees,
    collect_named_outputs, first_failure, instantiate_node, json_type_name, make_worktree_name, next_id,
    propagate_context, stamp_timing,
};

pub(in crate::engine) fn poll_node(
    node: &mut ExecNode,
    env: &EngineEnv<'_>,
    seq: &mut u64,
    actions: &mut Vec<Action>,
) {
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
