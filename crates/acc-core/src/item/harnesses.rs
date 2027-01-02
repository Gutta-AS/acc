//! Per-harness native JSON extractors (Claude, Codex, pi, ACP) turning
//! harness-specific item payloads into canonical [`super::ItemDetail`] values.

use serde_json::Value;

use crate::event::ItemKind;
use crate::wire::{owned, str_at};

use super::diff::{FileChangeKind, FileDiff, parse_unified, text_hunks, whole};
use super::{
    ItemDetail, LineTag, ToolKind, content_text, i32_at, input_paths, push_path, subject, tool, tool_of,
    without_bookkeeping,
};

/// Text the hand-back frame of a Claude subagent wraps its report in, after
/// which every line of the report is indented by two spaces.
const HAND_BACK_MARK: &str = "The report follows:\n";

/// How Claude 2.1.353 points at a report sent with `SubagentHandback`, in
/// the Agent call's result and in the task's `summary`: the report itself
/// is in the task's `handback_report`.
const HANDED_BACK_ELSEWHERE: &str = "This agent's report was delivered to you as a message";

/// The report a subagent sent with `SubagentHandback` (Claude 2.1.353, in
/// auto mode), under auto mode's warning when the review flagged it.
fn claude_handback(task: &Value) -> Option<String> {
    let report = task.get("handback_report")?;
    let text = str_at(report, "text").map(str::trim).filter(|t| !t.is_empty())?;
    Some(
        match str_at(report, "note").map(str::trim).filter(|n| !n.is_empty()) {
            Some(note) => format!("{note}\n\n{text}"),
            None => text.to_owned(),
        },
    )
}

/// The report inside a Claude subagent's tool result. Claude 2.1 wraps it
/// in a "[Subagent hand-back]" preamble and indents it; older versions
/// return it bare. A background launch's acknowledgement is no report.
fn claude_report(text: &str) -> Option<String> {
    if text.starts_with("Async agent launched successfully")
        || text.trim_start().starts_with(HANDED_BACK_ELSEWHERE)
    {
        return None;
    }
    let report = match text.split_once(HAND_BACK_MARK) {
        Some((_, rest)) => rest
            .lines()
            .map(|l| l.strip_prefix("  ").unwrap_or(l))
            .collect::<Vec<_>>()
            .join("\n"),
        None => text.to_owned(),
    };
    Some(report.trim().to_owned()).filter(|r| !r.is_empty())
}

/// A Claude `Agent`/`Task` call. The input names the agent and task; the
/// driver merges `task_*` frames under `task` and the structured result
/// (`toolUseResult`) under `result`.
fn claude_subagent(name: &str, ext: &Value, text: &str) -> ItemDetail {
    let null = Value::Null;
    let input = ext.get("input").unwrap_or(&null);
    let task = ext.get("task").unwrap_or(&null);
    let result = ext.get("result").unwrap_or(&null);
    let report = ext
        .get("content")
        .and_then(content_text)
        .or_else(|| (!text.is_empty()).then(|| text.to_owned()))
        .and_then(|t| claude_report(&t));
    let status = owned(task, "status")
        .or_else(|| owned(result, "status"))
        .or_else(|| {
            (ext.get("is_error").and_then(Value::as_bool) == Some(true)).then(|| "failed".to_owned())
        });
    ItemDetail::Subagent {
        tool: name.to_owned(),
        agent: owned(input, "subagent_type")
            .or_else(|| owned(task, "subagent_type"))
            .or_else(|| owned(result, "agentType")),
        description: owned(input, "description")
            .or_else(|| owned(task, "description"))
            .or_else(|| owned(result, "description"))
            .unwrap_or_default(),
        prompt: owned(input, "prompt")
            .or_else(|| owned(task, "prompt"))
            .or_else(|| owned(result, "prompt")),
        child: owned(result, "agentId").or_else(|| owned(task, "task_id")),
        status,
        output: claude_handback(task).or(report).or_else(|| {
            owned(task, "summary").filter(|s| !s.trim_start().starts_with(HANDED_BACK_ELSEWHERE))
        }),
        model: owned(result, "resolvedModel"),
        background: result.get("isAsync").and_then(Value::as_bool) == Some(true)
            || task.get("is_backgrounded").and_then(Value::as_bool) == Some(true),
    }
}

pub(super) fn claude(kind: ItemKind, ext: &Value, text: &str) -> ItemDetail {
    let name = str_at(ext, "name").unwrap_or("tool");
    if kind == ItemKind::Subagent {
        return claude_subagent(name, ext, text);
    }
    let input = ext.get("input").cloned().unwrap_or(Value::Null);
    let output = ext.get("content").and_then(content_text);
    match (kind, name) {
        (ItemKind::CommandExecution, _) => ItemDetail::Command {
            tool: name.to_owned(),
            command: owned(&input, "command").unwrap_or_default(),
            cwd: None,
            output: output.unwrap_or_else(|| text.to_owned()),
            exit_code: None,
        },
        (ItemKind::FileChange, "Edit" | "MultiEdit" | "Write") => {
            let path = owned(&input, "file_path").unwrap_or_default();
            let file = match name {
                "Write" => FileDiff::new(
                    path,
                    FileChangeKind::Add,
                    whole(str_at(&input, "content").unwrap_or_default(), LineTag::Add),
                ),
                "MultiEdit" => {
                    let hunks = input
                        .get("edits")
                        .and_then(Value::as_array)
                        .map(|edits| {
                            edits
                                .iter()
                                .flat_map(|e| {
                                    text_hunks(
                                        str_at(e, "old_string").unwrap_or_default(),
                                        str_at(e, "new_string").unwrap_or_default(),
                                        false,
                                    )
                                })
                                .collect()
                        })
                        .unwrap_or_default();
                    FileDiff::new(path, FileChangeKind::Update, hunks)
                }
                _ => FileDiff::new(
                    path,
                    FileChangeKind::Update,
                    text_hunks(
                        str_at(&input, "old_string").unwrap_or_default(),
                        str_at(&input, "new_string").unwrap_or_default(),
                        false,
                    ),
                ),
            };
            ItemDetail::FileChange {
                tool: name.to_owned(),
                files: vec![file],
            }
        }
        _ => tool(name, &input, output),
    }
}

/// A Codex collab tool call (`spawn_agent`, `wait_agent`, `send_input`,
/// `close_agent`, `resume_agent`), as the app-server's `collabAgentToolCall`
/// item. The driver merges the child thread's nickname or role as `agent`.
fn codex_subagent(ext: &Value, text: &str) -> ItemDetail {
    // 0.162: the spawn is a `subAgentActivity` naming the child thread and
    // its path (`/root/pong`); the driver merges `childStatus` and `report`
    // when it stops.
    if str_at(ext, "type") == Some("subAgentActivity") {
        let agent = str_at(ext, "agentPath")
            .and_then(|p| p.rsplit('/').next())
            .filter(|n| !n.is_empty())
            .map(str::to_owned);
        return ItemDetail::Subagent {
            tool: "spawnAgent".to_owned(),
            description: match &agent {
                Some(name) => format!("Spawn agent {name}"),
                None => "Spawn agent".to_owned(),
            },
            agent,
            prompt: None,
            child: owned(ext, "agentThreadId"),
            status: owned(ext, "childStatus").or_else(|| Some("running".to_owned())),
            output: owned(ext, "report"),
            model: owned(ext, "model"),
            background: ext.get("childStatus").is_none(),
        };
    }
    let tool = str_at(ext, "tool").unwrap_or("spawnAgent");
    let child = ext
        .get("receiverThreadIds")
        .and_then(Value::as_array)
        .and_then(|r| r.first())
        .and_then(Value::as_str)
        .map(str::to_owned);
    let state = child
        .as_deref()
        .and_then(|c| ext.pointer(&format!("/agentsStates/{}", escape_pointer(c))));
    let description = match tool {
        "spawnAgent" => "Spawn agent",
        "sendInput" => "Send input to agent",
        "wait" => "Wait for agent",
        "closeAgent" => "Close agent",
        "resumeAgent" => "Resume agent",
        other => other,
    };
    let description = match owned(ext, "agent") {
        Some(name) => format!("{description} {name}"),
        None => description.to_owned(),
    };
    ItemDetail::Subagent {
        tool: tool.to_owned(),
        agent: owned(ext, "agent"),
        description,
        prompt: owned(ext, "prompt"),
        child,
        status: state
            .and_then(|s| owned(s, "status"))
            .or_else(|| owned(ext, "childStatus"))
            .or_else(|| owned(ext, "status")),
        output: state
            .and_then(|s| owned(s, "message"))
            .filter(|m| !m.is_empty())
            .or_else(|| owned(ext, "report"))
            .or_else(|| (!text.is_empty()).then(|| text.to_owned())),
        model: owned(ext, "model"),
        background: false,
    }
}

/// Escapes a JSON Pointer reference token (RFC 6901).
fn escape_pointer(s: &str) -> String {
    s.replace('~', "~0").replace('/', "~1")
}

pub(super) fn codex(kind: ItemKind, ext: &Value, text: &str) -> ItemDetail {
    if kind == ItemKind::Subagent {
        return codex_subagent(ext, text);
    }
    match str_at(ext, "type") {
        Some("commandExecution") => {
            let command = match ext.get("command") {
                Some(Value::Array(argv)) => crate::shell::join(argv.iter().filter_map(Value::as_str)),
                Some(v) => v.as_str().unwrap_or_default().to_owned(),
                None => String::new(),
            };
            ItemDetail::Command {
                tool: "commandExecution".to_owned(),
                command,
                cwd: owned(ext, "cwd"),
                output: owned(ext, "aggregatedOutput").unwrap_or_else(|| text.to_owned()),
                exit_code: i32_at(ext, "exitCode"),
            }
        }
        Some("fileChange") => {
            let files = ext
                .get("changes")
                .and_then(Value::as_array)
                .map(|changes| changes.iter().flat_map(codex_change).collect())
                .unwrap_or_default();
            ItemDetail::FileChange {
                tool: "fileChange".to_owned(),
                files,
            }
        }
        Some("mcpToolCall") => {
            let name = format!(
                "{}/{}",
                str_at(ext, "server").unwrap_or("mcp"),
                str_at(ext, "tool").unwrap_or("tool")
            );
            let input = ext.get("arguments").cloned().unwrap_or(Value::Null);
            let output = ext.get("result").and_then(content_text).or_else(|| {
                ext.pointer("/error/message")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            });
            tool_of(&name, ToolKind::Mcp, &input, output)
        }
        Some("dynamicToolCall") => {
            let input = ext.get("arguments").cloned().unwrap_or(Value::Null);
            let output = ext.get("contentItems").and_then(content_text);
            tool(str_at(ext, "tool").unwrap_or("tool"), &input, output)
        }
        Some("webSearch") => {
            let input = match ext.get("action") {
                Some(action) if !action.is_null() => {
                    serde_json::json!({"query": ext.get("query"), "action": action})
                }
                _ => serde_json::json!({"query": ext.get("query")}),
            };
            tool_of("web_search", ToolKind::Fetch, &input, None)
        }
        Some(other) => tool(
            other,
            &without_bookkeeping(ext),
            (!text.is_empty()).then(|| text.to_owned()),
        ),
        None => match kind {
            ItemKind::CommandExecution => ItemDetail::Command {
                tool: "commandExecution".to_owned(),
                command: String::new(),
                cwd: None,
                output: text.to_owned(),
                exit_code: None,
            },
            _ => tool("tool", &without_bookkeeping(ext), None),
        },
    }
}

fn codex_change(change: &Value) -> Option<FileDiff> {
    let path = owned(change, "path")?;
    let diff = str_at(change, "diff").unwrap_or_default();
    let kind = change.get("kind").cloned().unwrap_or(Value::Null);
    let kind_name = str_at(&kind, "type").or_else(|| kind.as_str());
    let mut file = match kind_name {
        Some("add") => FileDiff::new(path, FileChangeKind::Add, whole(diff, LineTag::Add)),
        Some("delete") => FileDiff::new(path, FileChangeKind::Delete, whole(diff, LineTag::Remove)),
        _ => {
            let hunks = parse_unified(diff, &path)
                .into_iter()
                .flat_map(|f| f.hunks)
                .collect();
            FileDiff::new(path, FileChangeKind::Update, hunks)
        }
    };
    if let Some(to) = owned(&kind, "move_path").or_else(|| owned(&kind, "movePath")) {
        file.old_path = Some(std::mem::replace(&mut file.path, to));
        file.kind = FileChangeKind::Rename;
    }
    Some(file)
}

pub(super) fn pi(kind: ItemKind, ext: &Value, text: &str) -> ItemDetail {
    let name = str_at(ext, "tool").unwrap_or("tool");
    let args = ext.get("args").cloned().unwrap_or(Value::Null);
    let output = ext.get("result").and_then(content_text);
    if kind == ItemKind::Subagent {
        // pi-subagents: `{agent, task}`; batches and chains carry `tasks`.
        let first = args
            .get("tasks")
            .and_then(Value::as_array)
            .and_then(|t| t.first());
        let task = owned(&args, "task")
            .or_else(|| owned(&args, "prompt"))
            .or_else(|| first.and_then(|t| owned(t, "task")));
        let failed = ext.get("is_error").and_then(Value::as_bool) == Some(true);
        // An async launch's result only acknowledges it; `notify` is its report.
        let running = ext.pointer("/result/details/asyncId").is_some() && ext.get("notify").is_none();
        return ItemDetail::Subagent {
            tool: name.to_owned(),
            agent: owned(&args, "agent").or_else(|| first.and_then(|t| owned(t, "agent"))),
            description: owned(&args, "description")
                .or_else(|| task.as_deref().map(|t| crate::wire::one_line(t, 160)))
                .unwrap_or_default(),
            prompt: task,
            child: None,
            status: if running {
                Some("running".to_owned())
            } else {
                output
                    .as_ref()
                    .map(|_| if failed { "failed" } else { "completed" }.to_owned())
            },
            output: output.or_else(|| (!text.is_empty()).then(|| text.to_owned())),
            model: None,
            background: ext.pointer("/result/details/asyncId").is_some(),
        };
    }
    match (kind, name) {
        // A command the user ran (`!cmd`) names no tool.
        (ItemKind::CommandExecution, _) => ItemDetail::Command {
            tool: str_at(ext, "tool").unwrap_or("bash").to_owned(),
            command: owned(&args, "command")
                .or_else(|| owned(ext, "command"))
                .unwrap_or_default(),
            cwd: None,
            output: output
                .or_else(|| owned(ext, "output"))
                .unwrap_or_else(|| text.to_owned()),
            exit_code: i32_at(ext, "exitCode"),
        },
        (ItemKind::FileChange, "write") => {
            let path = owned(&args, "path").unwrap_or_default();
            let body = str_at(&args, "content").unwrap_or_default();
            ItemDetail::FileChange {
                tool: name.to_owned(),
                files: vec![FileDiff::new(
                    path,
                    FileChangeKind::Add,
                    whole(body, LineTag::Add),
                )],
            }
        }
        (ItemKind::FileChange, _) => {
            let path = owned(&args, "path").unwrap_or_default();
            let edits: Vec<(&str, &str)> = match args.get("edits").and_then(Value::as_array) {
                Some(edits) => edits
                    .iter()
                    .map(|e| {
                        (
                            str_at(e, "oldText").unwrap_or_default(),
                            str_at(e, "newText").unwrap_or_default(),
                        )
                    })
                    .collect(),
                None => vec![(
                    str_at(&args, "oldText").unwrap_or_default(),
                    str_at(&args, "newText").unwrap_or_default(),
                )],
            };
            let hunks = edits
                .into_iter()
                .flat_map(|(old, new)| text_hunks(old, new, false))
                .collect();
            ItemDetail::FileChange {
                tool: name.to_owned(),
                files: vec![FileDiff::new(path, FileChangeKind::Update, hunks)],
            }
        }
        _ => tool(name, &args, output),
    }
}

/// The tool's native name on an ACP tool call: `name` (opencode, agy), or
/// `_meta.tool_name` (Mistral Vibe: `bash`, `read_file`, `edit`, `task`, ...).
fn acp_tool_name(update: &Value) -> Option<&str> {
    str_at(update, "name")
        .or_else(|| update.pointer("/_meta/tool_name").and_then(Value::as_str))
        .filter(|n| !n.is_empty())
}

/// Whether an ACP tool call runs another agent: opencode's `task` (input
/// `subagent_type`/`agent`, `description`, `prompt`; `name` `subagent` or
/// `task` from 2.2), and agents that name the tool `subagent`, `task` or
/// `Task` with an agent and a prompt, Cursor's `_toolName: "task"` input,
/// Mistral Vibe's `_meta.effect_kind: "subagent"` / `_meta.tool_name: "task"`,
/// and Antigravity's `invoke_subagent` (input `Prompt`, `Role`, `TypeName`)
/// and `run_workflow` (input `Description`, `Script`: agents a script starts).
pub(crate) fn acp_is_subagent(update: &Value) -> bool {
    let input = update.get("rawInput").unwrap_or(&Value::Null);
    let title = str_at(update, "title").unwrap_or_default();
    let named = |k: &str| input.get(k).is_some_and(|v| v.is_string());
    let tool = acp_tool_name(update).map(str::to_ascii_lowercase);
    // Cursor 2026.11 titles the call "Task: <description>" and names the tool
    // in the input.
    let input_tool = str_at(input, "_toolName").map(str::to_ascii_lowercase);
    update.pointer("/_meta/effect_kind").and_then(Value::as_str) == Some("subagent")
        || matches!(
            tool.as_deref(),
            Some("subagent" | "task" | "invoke_subagent" | "run_workflow")
        )
        || matches!(input_tool.as_deref(), Some("subagent" | "task"))
        || (named("subagent_type") && (named("prompt") || named("description")))
        || (named("agent") && (named("task") || named("prompt")))
        || matches!(title, "task" | "Task" | "subagent" | "Subagent" | "Agent")
        || title.ends_with(" Subagent")
        || title.contains(" Subagent \u{2014} ")
}

/// A subagent tool's output: opencode 2.0 wraps the report in
/// `<subagent sessionID="…" state="…">`, 1.x starts with `task_id: ses_…`
/// and wraps it in `<task_result>`. Other agents return the report bare.
pub(super) fn acp_task_output(text: &str) -> (Option<String>, Option<String>) {
    let attr = |tag: &str, name: &str| {
        let open = text.find(tag)?;
        let head = &text[open..open + text[open..].find('>')?];
        let start = head.find(&format!("{name}=\""))? + name.len() + 2;
        head[start..].split('"').next().map(str::to_owned)
    };
    let child = attr("<subagent", "sessionID").or_else(|| {
        text.lines()
            .find_map(|l| l.strip_prefix("task_id: "))
            .and_then(|rest| rest.split_whitespace().next())
            .map(str::to_owned)
    });
    let inner = |open: &str, close: &str| {
        let start = text.find(open)?;
        let body = &text[start..];
        let body = &body[body.find('>')? + 1..];
        Some(body.split(close).next().unwrap_or(body))
    };
    let report = inner("<subagent", "</subagent>")
        .or_else(|| inner("<task_result", "</task_result>"))
        .unwrap_or(text)
        .trim();
    (child, (!report.is_empty()).then(|| report.to_owned()))
}

/// A subagent over ACP: its tool call, and the child session's record
/// under `subagent` when the agent announced it with `subagent_update`
/// (schema 1.34: `sessionId`, `title`, `description`, `state`, and the
/// `prompt` and `report` acc took from session-directed messages).
fn acp_subagent(name: &str, ext: &Value, output: Option<String>, text: &str) -> ItemDetail {
    let null = Value::Null;
    let input = ext.get("rawInput").unwrap_or(&null);
    let raw_out = ext.get("rawOutput").unwrap_or(&null);
    let sub = ext.get("subagent").unwrap_or(&null);
    let (child_in_text, report) = output.as_deref().map(acp_task_output).unwrap_or_default();
    let child = raw_out
        .pointer("/metadata/sessionID")
        .or_else(|| raw_out.pointer("/metadata/sessionId"))
        .or_else(|| raw_out.get("sessionId"))
        .or_else(|| ext.pointer("/_meta/child_session_id"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or(child_in_text)
        .or_else(|| owned(sub, "sessionId"));
    let title = owned(ext, "title").filter(|t| !t.is_empty());
    let label = owned(sub, "title").filter(|t| !t.is_empty());
    // The child's work state; an idle child says why it stopped, unless it
    // simply finished.
    let state = sub.get("state").unwrap_or(&null);
    let sub_status = match (str_at(state, "state"), str_at(state, "stopReason")) {
        (Some("idle"), Some(reason)) if reason != "end_turn" => Some(reason.to_owned()),
        (Some(s), _) => Some(s.to_owned()),
        _ => None,
    };
    let failure = state
        .pointer("/error/message")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let report = report
        .or_else(|| owned(sub, "report").filter(|r| !r.is_empty()))
        .or_else(|| {
            ext.pointer("/_meta/response")
                .and_then(Value::as_str)
                .filter(|r| !r.is_empty())
                .map(str::to_owned)
        })
        .or_else(|| (!text.is_empty()).then(|| text.to_owned()))
        .or(failure);
    // A child with no tool call to run under is its announcement's.
    let tool = if ext.get("toolCallId").is_none() && !sub.is_null() {
        "subagent_update"
    } else {
        name
    };
    ItemDetail::Subagent {
        tool: tool.to_owned(),
        agent: owned(input, "subagent_type")
            .or_else(|| owned(input, "agent"))
            .or_else(|| owned(input, "Role"))
            .or_else(|| owned(input, "TypeName"))
            .or_else(|| {
                ext.pointer("/_meta/agent")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .or_else(|| label.clone()),
        description: owned(input, "description")
            .or_else(|| owned(input, "Description"))
            .or_else(|| owned(sub, "description").filter(|d| !d.is_empty()))
            .or(title)
            .or(label)
            .unwrap_or_default(),
        prompt: owned(input, "prompt")
            .or_else(|| owned(input, "Prompt"))
            .or_else(|| owned(input, "task"))
            .or_else(|| {
                ext.pointer("/_meta/task")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .or_else(|| owned(sub, "prompt").filter(|p| !p.is_empty())),
        child,
        status: raw_out
            .pointer("/metadata/status")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .or(sub_status)
            .or_else(|| owned(ext, "status")),
        output: report,
        model: raw_out
            .pointer("/metadata/model/modelID")
            .and_then(Value::as_str)
            .map(str::to_owned),
        // opencode 2.3: the call returned while the child runs on.
        background: raw_out.pointer("/metadata/status").and_then(Value::as_str) == Some("running"),
    }
}

/// Antigravity's one tool for client-configured MCP servers, which it loads
/// lazily from 1.5.26: input `ServerName`, `ToolName` and the tool's own
/// `Arguments`.
const AGY_MCP_TOOL: &str = "call_mcp_tool";

/// An Antigravity `call_mcp_tool` call as the MCP tool it runs: named
/// `mcp__<server>__<tool>` (as Claude names MCP tools, so one policy rule
/// matches on both), with the tool's own arguments as its input.
fn acp_mcp_call(ext: &Value, title: String, output: Option<String>) -> ItemDetail {
    let raw = ext.get("rawInput").unwrap_or(&Value::Null);
    let tool = match (str_at(raw, "ServerName"), str_at(raw, "ToolName")) {
        (Some(server), Some(tool)) => format!("mcp__{server}__{tool}"),
        _ => AGY_MCP_TOOL.to_owned(),
    };
    let input = raw.get("Arguments").unwrap_or(raw).clone();
    ItemDetail::Tool {
        tool,
        kind: ToolKind::Mcp,
        title: if title.is_empty() { subject(&input) } else { title },
        input,
        output,
        paths: Vec::new(),
        progress: None,
    }
}

/// The item kind of an ACP tool call that isn't a subagent: by its tool
/// name when the agent gives one (`name`, opencode 2.2), else by ACP's
/// tool kind.
pub(crate) fn acp_tool_kind(update: &Value) -> ItemKind {
    // Antigravity marks its MCP calls `execute`; they run no command.
    if str_at(update, "name") == Some(AGY_MCP_TOOL) {
        return ItemKind::ToolCall;
    }
    match acp_tool_name(update).map(ToolKind::of) {
        Some(ToolKind::Shell) => ItemKind::CommandExecution,
        Some(ToolKind::Edit) => ItemKind::FileChange,
        _ => match str_at(update, "kind") {
            Some("execute") => ItemKind::CommandExecution,
            Some("edit" | "delete" | "move") => ItemKind::FileChange,
            _ => ItemKind::ToolCall,
        },
    }
}

pub(super) fn acp(kind: ItemKind, ext: &Value, text: &str) -> ItemDetail {
    let content: &[Value] = ext
        .get("content")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice);
    let acp_kind = str_at(ext, "kind").unwrap_or("other");
    let mut diffs: Vec<FileDiff> = content
        .iter()
        .filter(|c| str_at(c, "type") == Some("diff"))
        .map(|c| acp_diff(c, acp_kind == "delete"))
        .collect();
    // A delete without a diff to show: the files it removes.
    if diffs.is_empty() && acp_kind == "delete" {
        for loc in ext
            .get("locations")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(p) = str_at(loc, "path").filter(|p| !p.is_empty()) {
                diffs.push(FileDiff::new(p.to_owned(), FileChangeKind::Delete, Vec::new()));
            }
        }
    }
    // The tool's name when the agent gives one (opencode 2.2: `shell`,
    // `patch`, `read`, ...; Antigravity: `run_command`, `read_file`, ...;
    // Mistral Vibe: `_meta.tool_name`); otherwise ACP's tool kind (`read`,
    // `edit`, `execute`, ...) is the closest it has.
    let name = acp_tool_name(ext).unwrap_or(acp_kind);
    let tool_kind = match ToolKind::of(name) {
        ToolKind::Other => ToolKind::of(acp_kind),
        k => k,
    };
    if !diffs.is_empty() {
        return ItemDetail::FileChange {
            tool: name.to_owned(),
            files: diffs,
        };
    }
    let output = content
        .iter()
        .filter(|c| str_at(c, "type") == Some("content"))
        .filter_map(|c| c.pointer("/content/text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    let raw_out = ext.get("rawOutput").and_then(content_text);
    let output = if output.is_empty() { raw_out } else { Some(output) };
    // A tool call not started yet (an approval's preview) is a subagent by
    // what it says, as it would be when it starts.
    if kind == ItemKind::Subagent || (kind == ItemKind::ToolCall && acp_is_subagent(ext)) {
        return acp_subagent(name, ext, output, text);
    }
    let title = owned(ext, "title").unwrap_or_default();
    if name == AGY_MCP_TOOL {
        return acp_mcp_call(ext, title, output);
    }
    let input = ext.get("rawInput").cloned().unwrap_or(Value::Null);
    if kind == ItemKind::CommandExecution || acp_kind == "execute" || tool_kind == ToolKind::Shell {
        return ItemDetail::Command {
            tool: name.to_owned(),
            // Antigravity's `run_command`: `CommandLine`, `Cwd`.
            command: owned(&input, "command")
                .or_else(|| owned(&input, "CommandLine"))
                .unwrap_or(title),
            cwd: owned(&input, "cwd").or_else(|| owned(&input, "Cwd")),
            output: output.unwrap_or_else(|| text.to_owned()),
            exit_code: ext
                .pointer("/rawOutput/exitCode")
                .or_else(|| ext.pointer("/rawOutput/exit_code"))
                .and_then(Value::as_i64)
                .and_then(|n| i32::try_from(n).ok()),
        };
    }
    let mut paths = input_paths(&input);
    for loc in ext
        .get("locations")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some(p) = str_at(loc, "path") {
            push_path(&mut paths, p);
        }
    }
    ItemDetail::Tool {
        tool: name.to_owned(),
        kind: tool_kind,
        title: if title.is_empty() { subject(&input) } else { title },
        input,
        output,
        paths,
        progress: None,
    }
}

/// One ACP `diff` content block. No `oldText` is a new file; a `null`
/// `newText`, or an empty one in a `delete` tool call, removes the file.
fn acp_diff(c: &Value, deleting: bool) -> FileDiff {
    let path = str_at(c, "path").unwrap_or_default().to_owned();
    let old = c.get("oldText").and_then(Value::as_str);
    let new = c.get("newText").and_then(Value::as_str);
    match (old, new) {
        (Some(old), None) => FileDiff::new(path, FileChangeKind::Delete, whole(old, LineTag::Remove)),
        (Some(old), Some("")) if deleting => {
            FileDiff::new(path, FileChangeKind::Delete, whole(old, LineTag::Remove))
        }
        (None, _) if deleting => FileDiff::new(path, FileChangeKind::Delete, Vec::new()),
        (Some(old), Some(new)) => FileDiff::from_texts(&path, old, new, FileChangeKind::Update),
        (None, new) => FileDiff::new(
            path,
            FileChangeKind::Add,
            whole(new.unwrap_or_default(), LineTag::Add),
        ),
    }
}
