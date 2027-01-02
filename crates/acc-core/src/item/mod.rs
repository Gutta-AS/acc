//! Typed items, the same shape whatever the harness.
//!
//! Each driver feeds its harness's native item JSON through an [`ItemFeed`],
//! which emits the item events with an [`ItemDetail`] a UI can render
//! without knowing the harness: tool calls with their input and output,
//! shell commands with output and exit code, file changes as structured
//! diffs, and subagent runs. The native JSON rides along as `native`.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{Event, ItemId, ItemKind, ItemStatus};
use crate::harness::Harness;
use crate::wire::{owned, str_at};

mod diff;
mod harnesses;

pub use diff::{DiffLine, FileChangeKind, FileDiff, Hunk, LineTag, apply_patch_changes, parse_unified};
use harnesses::{acp, claude, codex, pi};
pub(crate) use harnesses::{acp_is_subagent, acp_tool_kind};

/// What an item is, in a harness-independent shape.
///
/// `tool` is always the harness's own name for the tool (`Bash`,
/// `commandExecution`, `execute`, `bash`), for display and for permission
/// rules that name it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ItemDetail {
    /// User or agent message, or reasoning: the item's text is the content.
    Text,
    Tool {
        tool: String,
        kind: ToolKind,
        /// One-line summary of what the tool acts on (path, pattern, URL...).
        title: String,
        /// The tool's arguments.
        input: Value,
        output: Option<String>,
        /// Files the tool acts on, as the harness gave them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        paths: Vec<String>,
        /// The latest status message of a call that is still running
        /// ("Waiting for input"), where the harness sends one. `None` once
        /// the call or its turn ended.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        progress: Option<String>,
    },
    Command {
        tool: String,
        command: String,
        cwd: Option<String>,
        output: String,
        exit_code: Option<i32>,
    },
    FileChange {
        tool: String,
        files: Vec<FileDiff>,
    },
    /// A run of another agent: what it was asked and what it reported. The
    /// child conversation's items carry this item's id as their `parent`.
    Subagent {
        tool: String,
        /// The agent type or name (Claude's `subagent_type`, opencode's
        /// agent, a Codex nickname or role), when known.
        agent: Option<String>,
        /// One-line summary of the task.
        description: String,
        prompt: Option<String>,
        /// The harness's id for the child conversation: Claude agent id,
        /// Codex thread id, opencode session id.
        child: Option<String>,
        /// The harness's own status word (`running`, `completed`, ...).
        status: Option<String>,
        /// The agent's final report, or its latest summary while it runs.
        output: Option<String>,
        model: Option<String>,
        /// It runs on after the turn that started it ends, until it
        /// reports back or the process exits.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        background: bool,
    },
}

/// ACC's kind of tool, the same on every harness.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Shell,
    Edit,
    Read,
    Fetch,
    Mcp,
    Other,
}

impl ToolKind {
    pub fn name(self) -> &'static str {
        match self {
            ToolKind::Shell => "shell",
            ToolKind::Edit => "edit",
            ToolKind::Read => "read",
            ToolKind::Fetch => "fetch",
            ToolKind::Mcp => "mcp",
            ToolKind::Other => "other",
        }
    }

    /// The kind of a harness's tool, by its name.
    pub fn of(tool: &str) -> Self {
        let t = tool.to_ascii_lowercase();
        match t.as_str() {
            "bash" | "shell" | "execute" | "exec_command" | "local_shell" | "run_terminal_cmd"
            | "terminal" | "commandexecution" | "run_command" => ToolKind::Shell,
            "edit" | "write" | "multiedit" | "notebookedit" | "apply_patch" | "patch" | "filechange"
            | "delete" | "move" | "write_file" | "edit_file" => ToolKind::Edit,
            "read" | "glob" | "grep" | "ls" | "view" | "search" | "find" | "list" | "read_file" => {
                ToolKind::Read
            }
            "webfetch" | "fetch" | "websearch" | "web_search" => ToolKind::Fetch,
            _ if t.starts_with("mcp") => ToolKind::Mcp,
            _ => ToolKind::Other,
        }
    }
}

/// Text of a tool result: a string, or content blocks of which text counts.
pub(super) fn content_text(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        Value::Array(blocks) => {
            let parts: Vec<&str> = blocks
                .iter()
                .filter_map(|b| {
                    str_at(b, "text").or_else(|| b.pointer("/content/text").and_then(Value::as_str))
                })
                .collect();
            (!parts.is_empty()).then(|| parts.join("\n"))
        }
        Value::Object(_) => v
            .get("content")
            .and_then(content_text)
            .or_else(|| owned(v, "text"))
            .or_else(|| owned(v, "output")),
        other => Some(other.to_string()),
    }
}

/// A short subject for a tool call from its input.
pub(super) fn subject(input: &Value) -> String {
    for key in [
        "command",
        "CommandLine",
        "file_path",
        "path",
        "filePath",
        "Path",
        "pattern",
        "url",
        "query",
        "description",
        "prompt",
    ] {
        if let Some(s) = str_at(input, key) {
            return crate::wire::one_line(s, 160);
        }
    }
    String::new()
}

pub(super) fn i32_at(v: &Value, key: &str) -> Option<i32> {
    v.get(key)
        .and_then(Value::as_i64)
        .and_then(|n| i32::try_from(n).ok())
}

/// Builds the typed detail of an item from its harness's native JSON.
///
/// `ext` is the item's native JSON with every update and the completion
/// merged over the start (later keys win); `text` is its streamed text.
fn detail(harness: Harness, kind: ItemKind, ext: &Value, text: &str) -> ItemDetail {
    match kind {
        ItemKind::UserMessage | ItemKind::AgentMessage | ItemKind::Reasoning => ItemDetail::Text,
        _ => match harness {
            Harness::Claude => claude(kind, ext, text),
            Harness::Codex => codex(kind, ext, text),
            Harness::Pi => pi(kind, ext, text),
            Harness::Cursor | Harness::Copilot | Harness::Opencode | Harness::Antigravity | Harness::Vibe => {
                acp(kind, ext, text)
            }
        },
    }
}

pub(super) fn tool(name: &str, input: &Value, output: Option<String>) -> ItemDetail {
    tool_of(name, ToolKind::of(name), input, output)
}

pub(super) fn tool_of(name: &str, kind: ToolKind, input: &Value, output: Option<String>) -> ItemDetail {
    ItemDetail::Tool {
        tool: name.to_owned(),
        kind,
        title: subject(input),
        input: input.clone(),
        output,
        paths: input_paths(input),
        progress: None,
    }
}

/// The files a tool's arguments name.
pub(super) fn input_paths(input: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    // `Path`: Antigravity's `read_file`, `write_file` and `edit_file`.
    for key in ["file_path", "path", "filePath", "notebook_path", "Path"] {
        if let Some(p) = str_at(input, key) {
            push_path(&mut paths, p);
        }
    }
    paths
}

pub(super) fn push_path(paths: &mut Vec<String>, p: &str) {
    if !p.is_empty() && !paths.iter().any(|q| q == p) {
        paths.push(p.to_owned());
    }
}

/// A time the harness stamped on an item frame, in milliseconds since the
/// Unix epoch.
fn time_at(native: &Value, key: &str) -> Option<u64> {
    native.get(key).and_then(Value::as_u64)
}

/// A native item without the bookkeeping keys every protocol adds, as the
/// input of a tool ACC has no shape for. Codex 0.166 times every item.
pub(super) fn without_bookkeeping(ext: &Value) -> Value {
    match ext {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(k, _)| {
                    !matches!(
                        k.as_str(),
                        "id" | "type" | "status" | "startedAtMs" | "completedAtMs"
                    )
                })
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Turns a harness's native item frames into typed item events.
///
/// Every driver sends its items through one, and so can anything else that
/// reads a harness's items (a transcript file, say). It keeps each item's
/// native JSON merged across frames and the text streamed into it, so every
/// [`Event::ItemStarted`], [`Event::ItemUpdated`] and [`Event::ItemCompleted`]
/// carries the item's whole [`ItemDetail`] so far. It also resolves what the
/// harness reports in its own words: the parent of a subagent's items,
/// whether an item failed, and message text sent only on completion.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ItemFeed {
    harness: Harness,
    items: HashMap<ItemId, Tracked>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Tracked {
    kind: ItemKind,
    /// Native JSON merged over every frame. Messages keep none: their
    /// detail is their text.
    ext: Value,
    /// Streamed text, for items whose detail reads it (command output, a
    /// subagent's report). Messages keep none.
    text: String,
    /// Whether any text was streamed in.
    streamed: bool,
    /// The running call's latest status message ([`ItemFeed::progress`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    progress: Option<String>,
}

impl ItemFeed {
    pub fn new(harness: Harness) -> Self {
        Self {
            harness,
            items: HashMap::new(),
        }
    }

    /// An item began, or started again with more to say (the same id).
    /// Without `parent`, the parent keys of the harness's JSON are read.
    pub fn start(
        &mut self,
        id: impl Into<ItemId>,
        kind: ItemKind,
        parent: Option<ItemId>,
        native: Value,
        out: &mut Vec<Event>,
    ) {
        let id = id.into();
        let parent = parent.or_else(|| parent_of(&native));
        let tracked = self.items.entry(id.clone()).or_insert_with(|| Tracked {
            kind,
            ext: Value::Null,
            text: String::new(),
            streamed: false,
            progress: None,
        });
        tracked.kind = kind;
        if !is_message(kind) {
            merge(&mut tracked.ext, &native);
        }
        let detail = self.view(&id);
        let started_at_ms = time_at(&native, "startedAtMs");
        out.push(Event::ItemStarted {
            id,
            kind,
            parent,
            detail,
            started_at_ms,
            native,
        });
    }

    /// Text streamed into an item.
    pub fn delta(&mut self, id: impl Into<ItemId>, text: impl Into<String>, out: &mut Vec<Event>) {
        let (id, text) = (id.into(), text.into());
        if let Some(t) = self.items.get_mut(&id) {
            t.streamed |= !text.is_empty();
            if !is_message(t.kind) {
                t.text.push_str(&text);
            }
        }
        out.push(Event::ItemDelta { id, text });
    }

    /// The item changed without finishing.
    pub fn update(&mut self, id: impl Into<ItemId>, native: Value, out: &mut Vec<Event>) {
        let id = id.into();
        self.absorb(&id, &native);
        let detail = self.view(&id);
        out.push(Event::ItemUpdated { id, detail, native });
    }

    /// The latest status message of a running tool call, or `None` when it
    /// no longer has one. Items that never started, and clearing where
    /// there is nothing to clear, emit nothing. The message is kept out of
    /// the merged native JSON, which can't drop a key again.
    pub fn progress(&mut self, id: impl Into<ItemId>, message: Option<String>, out: &mut Vec<Event>) {
        let id = id.into();
        let Some(t) = self.items.get_mut(&id) else { return };
        if message.is_none() && t.progress.is_none() {
            return;
        }
        t.progress = message;
        let detail = self.view(&id);
        out.push(Event::ItemUpdated {
            id,
            detail,
            native: Value::Null,
        });
    }

    /// The item finished. Failed when the harness's JSON says so (an error
    /// flag, or a failed, declined or rejected status).
    pub fn complete(&mut self, id: impl Into<ItemId>, native: Value, out: &mut Vec<Event>) {
        let id = id.into();
        self.absorb(&id, &native);
        if let Some(t) = self.items.get_mut(&id) {
            t.progress = None;
        }
        // Some harnesses only put a message's text in its completion.
        if let Some(t) = self.items.get_mut(&id)
            && is_message(t.kind)
            && !t.streamed
            && let Some(text) = owned(&native, "text").filter(|t| !t.is_empty())
        {
            t.streamed = true;
            out.push(Event::ItemDelta { id: id.clone(), text });
        }
        let status = if failed(&native) {
            ItemStatus::Failed
        } else {
            ItemStatus::Completed
        };
        let detail = self.view(&id);
        // A message is done once complete; tools keep their JSON, since a
        // background subagent reports after its call completed.
        if self.items.get(&id).is_some_and(|t| is_message(t.kind)) {
            self.items.remove(&id);
        }
        let completed_at_ms = time_at(&native, "completedAtMs");
        out.push(Event::ItemCompleted {
            id,
            status,
            detail,
            completed_at_ms,
            native,
        });
    }

    /// The detail of a tool call an approval is about: the item `id`'s
    /// native JSON so far (when it started) with `native` merged over it,
    /// without changing the item. `kind` is for an item that hasn't started.
    pub fn preview(&self, id: Option<&str>, kind: ItemKind, native: &Value) -> ItemDetail {
        let tracked = id.and_then(|id| self.items.get(id));
        let mut ext = tracked.map(|t| t.ext.clone()).unwrap_or(Value::Null);
        merge(&mut ext, native);
        let kind = tracked.map_or(kind, |t| t.kind);
        detail(self.harness, kind, &ext, tracked.map_or("", |t| t.text.as_str()))
    }

    /// The item's native JSON so far, every frame merged.
    pub(crate) fn native(&self, id: &str) -> Option<&Value> {
        self.items.get(id).map(|t| &t.ext)
    }

    fn absorb(&mut self, id: &str, native: &Value) {
        if let Some(t) = self.items.get_mut(id) {
            if !is_message(t.kind) {
                merge(&mut t.ext, native);
            }
        } else {
            // Never started (joined late): what this frame says is all there is.
            self.items.insert(
                id.to_owned(),
                Tracked {
                    kind: ItemKind::ToolCall,
                    ext: native.clone(),
                    text: String::new(),
                    streamed: false,
                    progress: None,
                },
            );
        }
    }

    fn view(&self, id: &str) -> ItemDetail {
        let Some(t) = self.items.get(id) else {
            return ItemDetail::Text;
        };
        let mut detail = detail(self.harness, t.kind, &t.ext, &t.text);
        if let ItemDetail::Tool { progress, .. } = &mut detail {
            progress.clone_from(&t.progress);
        }
        detail
    }
}

fn is_message(kind: ItemKind) -> bool {
    matches!(
        kind,
        ItemKind::UserMessage | ItemKind::AgentMessage | ItemKind::Reasoning
    )
}

/// Shallow merge: object keys from `from` overwrite `into`; a non-object
/// replaces it; null leaves it alone.
pub(crate) fn merge(into: &mut Value, from: &Value) {
    match (into, from) {
        (_, Value::Null) => {}
        (Value::Object(a), Value::Object(b)) => {
            for (k, v) in b {
                if !v.is_null() {
                    a.insert(k.clone(), v.clone());
                }
            }
        }
        (slot, v) => *slot = v.clone(),
    }
}

/// The subagent run an item belongs to, in the harness's own keys.
fn parent_of(native: &Value) -> Option<ItemId> {
    owned(native, "parent_tool_use_id").or_else(|| owned(native, "parentToolCallId"))
}

fn failed(native: &Value) -> bool {
    native.get("is_error").and_then(Value::as_bool) == Some(true)
        || matches!(
            str_at(native, "status"),
            Some("failed" | "declined" | "error" | "rejected")
        )
}

#[cfg(test)]
mod tests;
