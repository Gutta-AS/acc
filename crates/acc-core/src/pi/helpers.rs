//! Pure pi RPC helpers: built-in command palette, panel rendering, message/tool
//! decoding, subagent notifications, usage accumulation, and stderr notices.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use crate::command::{CommandEntry, CommandInput, CommandSource, Exec, OptionId};
use crate::event::{Event, ItemKind, Panel, PanelAction, PanelRow, PanelSection, Usage};
use crate::item::ItemFeed;

/// Built-in pi TUI commands. RPC mode does not expand these as `/name` text
/// ([slash-commands.md](https://github.com/earendil-works/pi)); ACC maps what
/// has a protocol path and marks the rest [`Exec::Terminal`].
pub(super) fn canonical_commands() -> Vec<CommandEntry> {
    let rpc = |name: &str, description: &str, arg: Option<&str>, method: &str| CommandEntry {
        source: CommandSource::Builtin,
        ..CommandEntry::rpc(name, description, arg, method)
    };
    let term = |name: &str, description: &str, arg: Option<&str>| CommandEntry {
        name: name.into(),
        description: description.into(),
        arg_hint: arg.map(str::to_owned),
        source: CommandSource::Builtin,
        exec: Exec::Terminal,
        input: CommandInput::None,
    };
    let option = |id| CommandInput::Option { id };
    vec![
        // Models and settings
        rpc(
            "settings",
            "Auto-compaction and message queueing",
            None,
            "get_state",
        ),
        rpc("model", "Switch model", Some("<provider/model>"), "set_model")
            .with_input(option(OptionId::Model)),
        rpc(
            "thinking",
            "Set thinking level",
            Some("<level>"),
            "set_thinking_level",
        )
        .with_input(option(OptionId::Effort)),
        term("scoped-models", "Configure models for interactive cycling", None),
        term("login", "Add provider authentication", Some("[provider]")),
        term("logout", "Remove provider authentication", None),
        term("llama", "Manage llama.cpp router models", None),
        // Sessions and context
        rpc("new", "Start a new session", None, "new_session"),
        rpc(
            "resume",
            "Switch to another saved session",
            Some("[path|id]"),
            "switch_session",
        ),
        rpc("name", "Name this session", Some("[name]"), "set_session_name"),
        rpc(
            "session",
            "Session info, tokens and cost",
            None,
            "get_session_stats",
        ),
        rpc("tree", "Navigate the session tree", None, "get_tree"),
        rpc(
            "fork",
            "Continue from an earlier message in a new session",
            None,
            "fork",
        ),
        rpc("clone", "Copy this session into a new one", None, "clone"),
        rpc(
            "compact",
            "Summarize older history",
            Some("[instructions]"),
            "compact",
        ),
        term("import", "Import and resume a JSONL session", Some("<path>")),
        // Export and share
        rpc(
            "copy",
            "Copy the last assistant message",
            None,
            "get_last_assistant_text",
        ),
        rpc(
            "export",
            "Export the session to HTML",
            Some("[path]"),
            "export_html",
        ),
        term("share", "Upload the session and return a viewer link", None),
        term("bug", "Prepare a private bug report", Some("[description]")),
        // Runtime and project
        term("trust", "Save a project trust decision", None),
        term(
            "reload",
            "Reload keybindings, extensions, skills, templates, themes",
            None,
        ),
        term("hotkeys", "Show active keyboard shortcuts", None),
        term("changelog", "Show changelog entries", None),
        term("quit", "Quit pi", None),
    ]
}

/// Draws an RPC response as panel `id`.
pub(super) fn panel(id: &str, data: &Value) -> Panel {
    let row = |label: &str, value: Option<String>| PanelRow {
        label: label.into(),
        value,
        ..PanelRow::default()
    };
    let num = |ptr: &str| data.pointer(ptr).and_then(Value::as_u64).map(|n| n.to_string());
    let text = |key: &str| data.get(key).and_then(Value::as_str).map(str::to_owned);
    let (title, rows) = match id {
        "session" => (
            "Session",
            vec![
                row("Session", text("sessionId")),
                row("File", text("sessionFile")),
                row("User messages", num("/userMessages")),
                row("Assistant messages", num("/assistantMessages")),
                row("Tool calls", num("/toolCalls")),
                row("Input tokens", num("/tokens/input")),
                row("Output tokens", num("/tokens/output")),
                row("Cache read", num("/tokens/cacheRead")),
                row("Cache write", num("/tokens/cacheWrite")),
                row(
                    "Cost",
                    data.get("cost")
                        .and_then(Value::as_f64)
                        .map(|c| format!("${c:.4}")),
                ),
                row(
                    "Context",
                    num("/contextUsage/tokens")
                        .map(|t| format!("{t} / {}", num("/contextUsage/contextWindow").unwrap_or_default())),
                ),
            ],
        ),
        "settings" => {
            let auto = data.get("autoCompactionEnabled").and_then(Value::as_bool);
            let modes = |key: &str, verb: &str| {
                let current = text(key);
                PanelRow {
                    actions: ["all", "one-at-a-time"]
                        .iter()
                        .filter(|m| current.as_deref() != Some(**m))
                        .map(|m| PanelAction::new(format!("Use {m}"), "settings", format!("{verb} {m}")))
                        .collect(),
                    ..row(
                        if verb == "steering" {
                            "Steering"
                        } else {
                            "Follow-ups"
                        },
                        current,
                    )
                }
            };
            (
                "Settings",
                vec![
                    PanelRow {
                        actions: auto
                            .map(|on| {
                                let (label, v) = if on {
                                    ("Turn off", "off")
                                } else {
                                    ("Turn on", "on")
                                };
                                vec![PanelAction::new(
                                    label,
                                    "settings",
                                    format!("auto-compaction {v}"),
                                )]
                            })
                            .unwrap_or_default(),
                        ..row(
                            "Auto-compaction",
                            auto.map(|on| if on { "on" } else { "off" }.into()),
                        )
                    },
                    modes("steeringMode", "steering"),
                    modes("followUpMode", "follow-up"),
                ],
            )
        }
        "fork" => (
            "Fork from a message",
            data.get("messages")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|m| {
                    let entry = m.get("entryId").and_then(Value::as_str)?;
                    let text = m.get("text").and_then(Value::as_str).unwrap_or_default();
                    Some(PanelRow {
                        label: text.lines().next().unwrap_or_default().to_owned(),
                        actions: vec![PanelAction::new("Fork here", "fork", entry)],
                        ..PanelRow::default()
                    })
                })
                .collect(),
        ),
        "tree" => (
            "Session tree",
            flatten_tree(data.get("tree"), 0)
                .into_iter()
                .map(|(depth, label)| {
                    row(
                        if depth == 0 { "Root" } else { "Child" },
                        Some(format!("{}{label}", "  ".repeat(depth))),
                    )
                })
                .collect(),
        ),
        "copy" => (
            "Last assistant message",
            vec![row(
                "Text",
                data.get("text").and_then(Value::as_str).map(str::to_owned),
            )],
        ),
        _ => ("", Vec::new()),
    };
    Panel {
        id: id.to_owned(),
        title: title.into(),
        sections: vec![PanelSection {
            rows: rows
                .into_iter()
                .filter(|r| r.value.is_some() || !r.actions.is_empty())
                .collect(),
            ..PanelSection::default()
        }],
    }
}

pub(super) fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

/// Flattens `get_tree`'s nested `{entry, children}` nodes for a panel.
pub(super) fn flatten_tree(tree: Option<&Value>, depth: usize) -> Vec<(usize, String)> {
    let mut rows = Vec::new();
    for node in tree.and_then(Value::as_array).into_iter().flatten() {
        let text = content_text(node.pointer("/entry/message/content"));
        let label = text
            .lines()
            .next()
            .map(|l| l.chars().take(80).collect())
            .filter(|s: &String| !s.is_empty())
            .or_else(|| {
                node.pointer("/entry/id")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "entry".into());
        rows.push((depth, label));
        rows.extend(flatten_tree(node.get("children"), depth + 1));
    }
    rows
}

pub(super) fn str_field(v: &Value, key: &str) -> String {
    v.get(key).and_then(Value::as_str).unwrap_or_default().to_owned()
}

/// `provider/id` for a pi `Model` object.
pub(super) fn model_ref(m: &Value) -> Option<String> {
    let provider = m.get("provider").and_then(Value::as_str)?;
    let id = m.get("id").and_then(Value::as_str)?;
    Some(format!("{provider}/{id}"))
}

/// The item kind of a call to pi tool `tool`.
pub fn tool_kind(tool: &str) -> ItemKind {
    match tool {
        "bash" | "powershell" => ItemKind::CommandExecution,
        "edit" | "write" => ItemKind::FileChange,
        // The pi-subagents extension's tool.
        "subagent" => ItemKind::Subagent,
        _ => ItemKind::ToolCall,
    }
}

/// Text of a pi message `content`: a string, or blocks of which only `text` counts.
pub fn content_text(content: Option<&Value>) -> String {
    match content {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(""),
        _ => String::new(),
    }
}

/// An async `subagent` launch's run id (pi-subagents `async: true`): its
/// result only acknowledges it, and its `subagent-notify` completes it.
pub fn async_run<'a>(tool: &str, details: Option<&'a Value>, is_error: bool) -> Option<&'a str> {
    details
        .and_then(|d| d.get("asyncId"))
        .and_then(Value::as_str)
        .filter(|_| !is_error && tool == "subagent")
}

/// pi-subagents' report of finished async runs (a `subagent-notify` custom
/// message): completes the calls that launched them, with the report as
/// their output.
pub fn subagent_notify(
    items: &mut ItemFeed,
    background: &mut HashMap<String, String>,
    msg: &Value,
    out: &mut Vec<Event>,
) {
    if msg.get("customType").and_then(Value::as_str) != Some("subagent-notify") {
        return;
    }
    let Some(runs) = msg.pointer("/details/runs").and_then(Value::as_array) else {
        return;
    };
    let text = content_text(msg.get("content"));
    for run in runs {
        let Some(id) = run
            .get("runId")
            .and_then(Value::as_str)
            .and_then(|r| background.remove(r))
        else {
            continue;
        };
        let failed = run.get("status").and_then(Value::as_str) != Some("completed");
        items.complete(
            id,
            json!({
                "notify": run,
                "result": {"content": [{"type": "text", "text": text}]},
                "is_error": failed,
            }),
            out,
        );
    }
}

/// What to show for a user message: its text, or `[image]` when it is only images.
pub fn user_text(content: Option<&Value>) -> String {
    let text = content_text(content);
    let images = content.and_then(Value::as_array).is_some_and(|blocks| {
        blocks
            .iter()
            .any(|b| b.get("type").and_then(Value::as_str) == Some("image"))
    });
    if text.is_empty() && images {
        "[image]".to_owned()
    } else {
        text
    }
}

/// Adds one assistant message's usage to the running totals. pi's context
/// fill is the last response's total tokens.
pub fn add_usage(total: &mut Usage, u: &Value) {
    let get = |k: &str| u.get(k).and_then(Value::as_u64);
    let add = |slot: &mut Option<u64>, v: Option<u64>| {
        if let Some(v) = v {
            *slot = Some(slot.unwrap_or(0) + v);
        }
    };
    add(&mut total.input_tokens, get("input"));
    add(&mut total.output_tokens, get("output"));
    add(&mut total.cache_read_tokens, get("cacheRead"));
    add(&mut total.cache_write_tokens, get("cacheWrite"));
    if let Some(cost) = u.pointer("/cost/total").and_then(Value::as_f64) {
        total.cost_usd = Some(total.cost_usd.unwrap_or(0.0) + cost);
    }
    if let Some(t) = get("totalTokens").filter(|t| *t > 0) {
        total.context_used = Some(t);
    }
}

/// What an `extension_error` record reports: which extension, on which
/// event, and the error.
pub(super) fn extension_error(v: &Value) -> String {
    let field = |k: &str| v.get(k).and_then(Value::as_str).filter(|s| !s.is_empty());
    let error = field("error").unwrap_or("unknown error");
    match (field("extensionPath"), field("event")) {
        (Some(path), Some(event)) => format!("Extension {path} failed on {event}: {error}"),
        (Some(path), None) => format!("Extension {path} failed: {error}"),
        (None, Some(event)) => format!("Extension failed on {event}: {error}"),
        (None, None) => format!("Extension failed: {error}"),
    }
}

/// A line pi wrote to stderr, as a notice: the diagnostics it reports
/// there in RPC mode (`Warning: Could not restore model ...` after
/// `switch_session` or `fork`, an extension that fails to load). Colour
/// codes are dropped and blank lines skipped.
pub(super) fn stderr_notice(line: &str) -> Option<Event> {
    let message = strip_ansi(line).trim().to_owned();
    (!message.is_empty()).then_some(Event::Notice { message })
}

/// `s` without ANSI escape sequences (CSI `ESC [ ... final`, or a lone
/// `ESC` and the byte after it).
pub(super) fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            out.push(c);
            continue;
        }
        if chars.next() == Some('[') {
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        }
    }
    out
}
