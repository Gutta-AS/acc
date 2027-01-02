//! Pure sans-IO evaluation functions for [`crate::FlowEngine`]: node
//! instantiation, polling, completion, context propagation, output aggregation,
//! and trace extraction.

use std::collections::{BTreeMap, HashSet};

use serde_json::{Map as JsonMap, Value};

use crate::spec::{AgentDefaults, Node};

mod complete;
mod poll;

pub(in crate::engine) use complete::complete_node;
pub(in crate::engine) use poll::poll_node;

use super::types::{ExecKind, ExecNode, NodeOutput, NodeStatus, NodeTrace, WorktreeRef};

pub(in crate::engine) struct EngineEnv<'a> {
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

pub(in crate::engine) fn instantiate_node(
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

pub(in crate::engine) fn has_waiting_gate(node: &ExecNode) -> bool {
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

pub(in crate::engine) fn collect_traces(
    node: &ExecNode,
    parent_instance_id: Option<&str>,
    out: &mut Vec<NodeTrace>,
) {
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
