//! pi driver (`pi --mode rpc`).
//!
//! The RPC protocol is strict JSONL on stdio: commands carry an optional `id`
//! that their `response` echoes; session events carry none. Built-in TUI
//! commands (`/compact`, `/name`, ...) are not expanded in RPC mode, so the
//! driver maps them to their RPC equivalents; extension, prompt-template and
//! skill commands are sent as prompt text and pi expands them. Built-in TUI
//! commands absent from `get_commands` are listed in the palette (Rpc/panel
//! or `Exec::Terminal`). pi has no approval / yolo mode of its own: tools run
//! freely, and "blocked" means an extension dialog (`extension_ui_request`),
//! which ACC surfaces as a permission request (or auto-answers via `Policy`).
//!
//! Checked against pi 1.4.0 (`@earendil-works/pi-coding-agent`); the fixtures
//! in `tests/fixtures/pi/` are recorded from 1.1.0, except
//! `rpc-1.6.0-diagnostics.jsonl` (`extension_error` and stderr diagnostics)
//! from 1.6.0. pi writes diagnostics to stderr, never stdout, so the launch
//! script appends its stderr to the log and the driver shows each non-JSON
//! line as a notice. See
//! `research/commands-and-options/pi-opencode.md`.
//!
//! pi's session files hold the same message objects as its RPC events, so
//! the helpers that read a message ([`content_text`], [`tool_kind`], ...) are
//! public for readers of those files.

use std::collections::HashMap;

use serde_json::{Map, Value, json};

use crate::command::{
    Apply, Attachment, Command, CommandEntry, CommandInput, CommandSource, Exec, OptionDef, OptionId,
    split_verb, validate_attachments,
};
use crate::driver::{Driver, DriverError};
use crate::event::{Event, ItemKind, PermissionOption, PermissionOptionKind, Usage};
use crate::harness::{Harness, LaunchSpec};
use crate::image;
use crate::item::ItemFeed;
use crate::ndjson::{Frame, LineFramer};
use crate::state::{BlockKind, RunState, SessionState, StateSource};
use crate::wire::title_at;

mod helpers;

pub use helpers::{add_usage, async_run, content_text, subagent_notify, tool_kind, user_text};
use helpers::{canonical_commands, extension_error, model_ref, obj, panel, stderr_notice, str_field};

/// Longest RPC record accepted. `agent_end` repeats the run's messages, so
/// records with large tool outputs can be several megabytes.
pub const MAX_LINE: usize = 64 * 1024 * 1024;

/// Option id that cancels a pi dialog in [`Command::AnswerPermission`].
pub const CANCEL: &str = "cancel";

/// What an RPC request ACC sent was for, keyed by its `id`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
enum Pending {
    SetThinking(String),
    /// Data for a panel ACC draws; the response is also handled as usual.
    Panel(#[serde(deserialize_with = "crate::wire::static_str")] crate::wire::StaticStr),
    /// A change made from a panel; the panel is fetched again afterwards.
    PanelAction(#[serde(deserialize_with = "crate::wire::static_str")] crate::wire::StaticStr),
    /// A `new_session`, `clone`, `switch_session`, `fork`, or its follow-up
    /// `get_state` request. Prompts wait in `queued_prompts` until this clears.
    SessionSwitch,
    /// Any other request; its response is handled by `command`.
    Plain,
}

/// An open extension dialog.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
enum Dialog {
    Select(Vec<String>),
    Confirm,
    /// `input` and `editor`: the answer is free text.
    Text,
}

/// Drives `pi --mode rpc`.
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct PiDriver {
    /// Every item the harness reported, for their typed detail.
    items: ItemFeed,
    framer: LineFramer,
    id_prefix: String,
    next_id: u64,
    pending: HashMap<String, Pending>,
    dialogs: HashMap<String, Dialog>,
    /// Dialogs ACC answered, reported as resolved once pi moves on.
    answered: Vec<String>,
    outgoing: Vec<u8>,
    /// Prompts sent while a session switch (`new_session`, `clone`,
    /// `switch_session`) is in flight, flushed once the new session is active.
    #[serde(default)]
    queued_prompts: Vec<(String, Vec<Attachment>)>,
    native_id: Option<String>,
    /// The session name pi last reported, from `/name`.
    #[serde(default)]
    title: Option<String>,
    streaming: bool,
    blocked: bool,
    last_error: Option<String>,
    msg_seq: u64,
    current_msg: Option<String>,
    shell_items: HashMap<String, bool>,
    /// pi-subagents runs launched with `async: true` and not yet reported
    /// back, by run id, with the `subagent` call that launched them. Each
    /// one's `subagent-notify` wakes the agent for another turn.
    background: HashMap<String, String>,
    usage: Usage,
    commands: Vec<CommandEntry>,
    options: Vec<OptionDef>,
}

impl Default for PiDriver {
    fn default() -> Self {
        Self::new()
    }
}

impl PiDriver {
    pub fn new() -> Self {
        Self {
            items: ItemFeed::new(Harness::Pi),
            framer: LineFramer::new(MAX_LINE),
            id_prefix: "acc".into(),
            next_id: 0,
            pending: HashMap::new(),
            dialogs: HashMap::new(),
            answered: Vec::new(),
            outgoing: Vec::new(),
            queued_prompts: Vec::new(),
            native_id: None,
            title: None,
            streaming: false,
            blocked: false,
            last_error: None,
            msg_seq: 0,
            current_msg: None,
            shell_items: HashMap::new(),
            background: HashMap::new(),
            usage: Usage::default(),
            commands: canonical_commands(),
            options: vec![
                OptionDef {
                    id: OptionId::Model,
                    values: vec![],
                    labels: Vec::new(),
                    current: None,
                    apply: Apply::NextTurn,
                },
                OptionDef {
                    id: OptionId::Effort,
                    values: vec![],
                    labels: Vec::new(),
                    current: None,
                    apply: Apply::NextTurn,
                },
            ],
        }
    }

    /// Uses `prefix` for request ids. Clients sharing one detached session
    /// see each other's responses in the shared log, so each should use its
    /// own prefix (`[A-Za-z0-9_-]`).
    pub fn with_id_prefix(prefix: &str) -> Self {
        Self {
            id_prefix: prefix.to_owned(),
            ..Self::new()
        }
    }

    /// The session id ACC resumes with: the session file when pi saves one,
    /// otherwise the session UUID.
    pub fn native_id(&self) -> Option<&str> {
        self.native_id.as_deref()
    }

    /// True while pi is running an agent turn.
    pub fn is_streaming(&self) -> bool {
        self.streaming
    }

    fn request(&mut self, mut body: Map<String, Value>, pending: Pending) -> Vec<u8> {
        self.next_id += 1;
        let id = format!("{}-{}", self.id_prefix, self.next_id);
        body.insert("id".into(), Value::String(id.clone()));
        self.pending.insert(id, pending);
        let mut line = Value::Object(body).to_string().into_bytes();
        line.push(b'\n');
        line
    }

    fn simple(&mut self, kind: &str) -> Vec<u8> {
        self.request(obj(json!({ "type": kind })), Pending::Plain)
    }

    fn session_switch(&mut self, kind: &str) -> Vec<u8> {
        self.request(obj(json!({ "type": kind })), Pending::SessionSwitch)
    }

    fn session_switching(&self) -> bool {
        self.pending.values().any(|p| matches!(p, Pending::SessionSwitch))
    }

    fn flush_queued_prompts(&mut self) {
        if self.session_switching() {
            return;
        }
        let mut iter = std::mem::take(&mut self.queued_prompts).into_iter();
        while let Some((text, attachments)) = iter.next() {
            let bytes = self.prompt(text, &attachments);
            self.outgoing.extend(bytes);
            if self.session_switching() {
                self.queued_prompts.extend(iter);
                break;
            }
        }
    }

    fn state(&self, state: RunState, message: Option<String>) -> Event {
        Event::StateChanged(SessionState {
            state,
            message,
            source: StateSource::Native,
            observed_at_ms: 0,
        })
    }

    fn option_mut(&mut self, id: OptionId) -> Option<&mut OptionDef> {
        self.options.iter_mut().find(|o| o.id == id)
    }

    fn set_current(&mut self, id: OptionId, value: Option<String>) {
        if let Some(o) = self.option_mut(id) {
            o.current = value;
        }
    }

    fn handle(&mut self, v: Value, out: &mut Vec<Event>) {
        let Some(kind) = v.get("type").and_then(Value::as_str) else {
            out.push(Event::Unrecognized { raw: v.to_string() });
            return;
        };
        match kind {
            "response" => self.on_response(&v, out),
            "agent_start" => {
                self.streaming = true;
                self.last_error = None;
                out.push(self.state(RunState::Working { progress: None }, None));
            }
            "agent_settled" => {
                self.streaming = false;
                self.blocked = false;
                self.resolve_dialogs(out);
                let aborted = v.get("aborted").and_then(Value::as_bool).unwrap_or(false);
                let state = match (aborted, self.last_error.take()) {
                    (true, _) => self.state(RunState::Idle, None),
                    (false, Some(err)) => self.state(RunState::Error, Some(err)),
                    (false, None) if !self.background.is_empty() => self.state(RunState::Waiting, None),
                    (false, None) => self.state(RunState::Done, None),
                };
                out.push(state);
                out.push(Event::TurnCompleted);
            }
            "agent_end" | "turn_start" | "turn_end" | "queue_update" | "entry_appended" => {}
            "message_start" => self.on_message_start(&v, out),
            "message_update" => self.on_message_update(&v, out),
            "message_end" => self.on_message_end(&v, out),
            "tool_execution_start" => {
                self.resume_working(out);
                let id = str_field(&v, "toolCallId");
                let tool = str_field(&v, "toolName");
                self.items.start(
                    id,
                    tool_kind(&tool),
                    None,
                    json!({ "tool": tool, "args": v.get("args").cloned().unwrap_or(Value::Null) }),
                    out,
                );
            }
            "tool_execution_update" => self.resume_working(out),
            "tool_execution_end" => {
                self.resume_working(out);
                let id = str_field(&v, "toolCallId");
                let is_error = v.get("isError").and_then(Value::as_bool).unwrap_or(false);
                let extensions = json!({
                    "result": v.get("result").cloned().unwrap_or(Value::Null),
                    "is_error": is_error,
                    "duration_ms": v.get("durationMs").cloned().unwrap_or(Value::Null),
                });
                let details = v.pointer("/result/details");
                if let Some(run) = async_run(&str_field(&v, "toolName"), details, is_error) {
                    self.background.insert(run.to_owned(), id.clone());
                    self.items.update(id, extensions, out);
                } else {
                    self.items.complete(id, extensions, out);
                }
            }
            "bash_execution_update" => {
                let id = format!("bash-{}", str_field(&v, "id"));
                if self.shell_items.insert(id.clone(), true).is_none() {
                    self.items
                        .start(id.clone(), ItemKind::CommandExecution, None, Value::Null, out);
                }
                self.items.delta(id, str_field(&v, "delta"), out);
            }
            "compaction_start" => {
                out.push(self.state(RunState::Working { progress: None }, Some("compacting".into())));
            }
            "compaction_end" => {
                if !self.streaming {
                    out.push(self.state(RunState::Idle, None));
                }
            }
            "auto_retry_start" => {
                let msg = v.get("errorMessage").and_then(Value::as_str).map(str::to_owned);
                out.push(self.state(RunState::Working { progress: None }, msg));
            }
            "auto_retry_end" => {
                if v.get("success").and_then(Value::as_bool) == Some(false) {
                    self.last_error = v.get("finalError").and_then(Value::as_str).map(str::to_owned);
                }
            }
            "summarization_retry_scheduled"
            | "summarization_retry_attempt_start"
            | "summarization_retry_finished" => {}
            "thinking_level_changed" => {
                let level = v.get("level").and_then(Value::as_str).map(str::to_owned);
                self.set_current(OptionId::Effort, level);
                out.push(Event::OptionsChanged);
            }
            "session_info_changed" => {}
            "extension_ui_request" => self.on_ui_request(&v, out),
            // An extension's handler threw (pi 1.6.0+, `pi.events` handlers too).
            "extension_error" => out.push(Event::Notice {
                message: extension_error(&v),
            }),
            _ => out.push(Event::Unrecognized { raw: v.to_string() }),
        }
    }

    /// Run activity after a dialog means it was answered (by ACC, another
    /// client sharing the session, or pi's own timeout): pi is working again.
    fn resume_working(&mut self, out: &mut Vec<Event>) {
        if self.blocked {
            self.blocked = false;
            self.resolve_dialogs(out);
            out.push(self.state(RunState::Working { progress: None }, None));
        }
    }

    fn resolve_dialogs(&mut self, out: &mut Vec<Event>) {
        let mut ids: Vec<String> = self.dialogs.drain().map(|(id, _)| id).collect();
        ids.append(&mut self.answered);
        ids.sort_unstable();
        out.extend(
            ids.into_iter()
                .map(|request_id| Event::PermissionResolved { request_id }),
        );
    }

    fn on_response(&mut self, v: &Value, out: &mut Vec<Event>) {
        let id = v.get("id").and_then(Value::as_str).unwrap_or_default();
        let pending = self.pending.remove(id);
        let command = str_field(v, "command");
        if v.get("success").and_then(Value::as_bool) != Some(true) {
            let id = id.to_owned();
            if self.shell_items.remove(&format!("bash-{id}")).is_some() {
                self.items.complete(format!("bash-{id}"), Value::Null, out);
            }
            out.push(Event::Notice {
                message: format!("{command} failed: {}", str_field(v, "error")),
            });
            if matches!(pending, Some(Pending::SessionSwitch)) {
                self.flush_queued_prompts();
            }
            return;
        }
        let data = v.get("data").cloned().unwrap_or(Value::Null);
        match &pending {
            Some(Pending::Panel(panel_id)) => out.push(Event::Panel(panel(panel_id, &data))),
            Some(Pending::PanelAction(panel_id)) => {
                let req = self.open_panel(panel_id);
                self.outgoing.extend(req);
            }
            _ => {}
        }
        if command == "export_html"
            && let Some(path) = data.get("path").and_then(Value::as_str)
        {
            out.push(Event::Notice {
                message: format!("Exported to {path}"),
            });
        }
        let changed = match command.as_str() {
            "get_commands" => Some(Event::CommandsChanged),
            "get_state"
            | "get_available_models"
            | "get_available_thinking_levels"
            | "set_model"
            | "set_thinking_level"
            | "cycle_thinking_level" => Some(Event::OptionsChanged),
            _ => None,
        };
        match command.as_str() {
            "get_state" => {
                self.on_state(&data, out);
                if matches!(pending, Some(Pending::SessionSwitch)) {
                    self.flush_queued_prompts();
                }
            }
            "get_commands" => self.on_commands(&data),
            "get_available_models" => {
                let values = data
                    .get("models")
                    .and_then(Value::as_array)
                    .map(|ms| ms.iter().filter_map(model_ref).collect())
                    .unwrap_or_default();
                if let Some(o) = self.option_mut(OptionId::Model) {
                    o.values = values;
                }
            }
            "get_available_thinking_levels" => {
                let values = data
                    .get("levels")
                    .and_then(Value::as_array)
                    .map(|ls| ls.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                    .unwrap_or_default();
                if let Some(o) = self.option_mut(OptionId::Effort) {
                    o.values = values;
                }
            }
            "set_model" => {
                if let Some(window) = data.get("contextWindow").and_then(Value::as_u64) {
                    self.usage.context_window = Some(window);
                }
                self.set_current(OptionId::Model, model_ref(&data));
                // Thinking levels depend on the model.
                let req = self.simple("get_available_thinking_levels");
                self.outgoing.extend(req);
            }
            "set_thinking_level" => {
                if let Some(Pending::SetThinking(level)) = pending {
                    self.set_current(OptionId::Effort, Some(level));
                }
            }
            "cycle_thinking_level" => {
                let level = data.get("level").and_then(Value::as_str).map(str::to_owned);
                self.set_current(OptionId::Effort, level);
            }
            "set_session_name" => {
                let req = self.simple("get_state");
                self.outgoing.extend(req);
            }
            "new_session" | "switch_session" | "clone" | "fork" => {
                if data.get("cancelled").and_then(Value::as_bool) != Some(true) {
                    self.usage = Usage {
                        context_window: self.usage.context_window,
                        ..Usage::default()
                    };
                    let req = self.session_switch("get_state");
                    self.outgoing.extend(req);
                } else {
                    self.flush_queued_prompts();
                }
            }
            "get_session_stats" => {
                let tokens = data.get("tokens");
                let tok = |k: &str| tokens.and_then(|t| t.get(k)).and_then(Value::as_u64);
                self.usage.input_tokens = tok("input");
                self.usage.output_tokens = tok("output");
                self.usage.cache_read_tokens = tok("cacheRead");
                self.usage.cache_write_tokens = tok("cacheWrite");
                self.usage.cost_usd = data.get("cost").and_then(Value::as_f64);
                if let Some(ctx) = data.get("contextUsage") {
                    self.usage.context_used = ctx.get("tokens").and_then(Value::as_u64);
                    if let Some(w) = ctx.get("contextWindow").and_then(Value::as_u64) {
                        self.usage.context_window = Some(w);
                    }
                }
                out.push(Event::Usage(self.usage.clone()));
            }
            "bash" => {
                let item = format!("bash-{id}");
                if self.shell_items.remove(&item).is_none() {
                    // No output was streamed; still report the command.
                    self.items
                        .start(item.clone(), ItemKind::CommandExecution, None, Value::Null, out);
                }
                self.items.complete(item, data, out);
            }
            _ => {}
        }
        out.extend(changed);
    }

    fn on_state(&mut self, data: &Value, out: &mut Vec<Event>) {
        let native = data
            .get("sessionFile")
            .and_then(Value::as_str)
            .or_else(|| data.get("sessionId").and_then(Value::as_str))
            .map(str::to_owned);
        let model = data.get("model").and_then(model_ref);
        if let Some(window) = data.pointer("/model/contextWindow").and_then(Value::as_u64) {
            self.usage.context_window = Some(window);
        }
        self.set_current(OptionId::Model, model.clone());
        let level = data
            .get("thinkingLevel")
            .and_then(Value::as_str)
            .map(str::to_owned);
        self.set_current(OptionId::Effort, level);
        let streaming = data.get("isStreaming").and_then(Value::as_bool).unwrap_or(false);
        let title = title_at(data, "sessionName");
        if let Some(native) = native
            && self.native_id.as_deref() != Some(native.as_str())
        {
            self.native_id = Some(native.clone());
            out.push(Event::SessionStarted {
                harness: Harness::Pi,
                native_id: native,
                model,
            });
            self.streaming = streaming;
            out.push(if streaming {
                self.state(RunState::Working { progress: None }, None)
            } else {
                self.state(RunState::Idle, None)
            });
        }
        if title != self.title {
            self.title.clone_from(&title);
            if let Some(title) = title {
                out.push(Event::TitleChanged { title });
            }
        }
    }

    fn on_commands(&mut self, data: &Value) {
        let mut entries = canonical_commands();
        let listed = data.get("commands").and_then(Value::as_array);
        for c in listed.into_iter().flatten() {
            let Some(name) = c.get("name").and_then(Value::as_str) else {
                continue;
            };
            if entries.iter().any(|e| e.name == name) {
                continue;
            }
            let source = match c.get("source").and_then(Value::as_str) {
                Some("skill") => CommandSource::Skill,
                Some("prompt") => CommandSource::Custom,
                _ => CommandSource::Plugin,
            };
            entries.push(CommandEntry {
                name: name.to_owned(),
                description: c
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                arg_hint: None,
                source,
                exec: Exec::Text,
                input: CommandInput::None,
            });
        }
        self.commands = entries;
    }

    fn on_message_start(&mut self, v: &Value, out: &mut Vec<Event>) {
        let Some(msg) = v.get("message") else { return };
        match msg.get("role").and_then(Value::as_str) {
            Some("user") => {
                self.msg_seq += 1;
                let id = format!("u{}", self.msg_seq);
                let images = image::native(&image::refs_in(msg.get("content")));
                self.items
                    .start(id.clone(), ItemKind::UserMessage, None, images, out);
                let text = user_text(msg.get("content"));
                if !text.is_empty() {
                    self.items.delta(id, text, out);
                }
            }
            Some("assistant") => {
                self.resume_working(out);
                self.msg_seq += 1;
                let id = format!("m{}", self.msg_seq);
                self.current_msg = Some(id.clone());
                // The start record already holds the first chunk, which is
                // then repeated as a delta, so its content is ignored here.
                self.items
                    .start(id, ItemKind::AgentMessage, None, Value::Null, out);
            }
            _ => {}
        }
    }

    fn on_message_update(&mut self, v: &Value, out: &mut Vec<Event>) {
        let Some(ev) = v.get("assistantMessageEvent") else {
            return;
        };
        let Some(msg) = self.current_msg.clone() else {
            return;
        };
        let idx = ev.get("contentIndex").and_then(Value::as_u64).unwrap_or(0);
        let reasoning = format!("{msg}.{idx}");
        match ev.get("type").and_then(Value::as_str) {
            Some("text_delta") => self.items.delta(msg, str_field(ev, "delta"), out),
            Some("thinking_start") => {
                self.items
                    .start(reasoning, ItemKind::Reasoning, None, Value::Null, out)
            }
            Some("thinking_delta") => self.items.delta(reasoning, str_field(ev, "delta"), out),
            Some("thinking_end") => self.items.complete(reasoning, Value::Null, out),
            _ => {}
        }
    }

    fn on_message_end(&mut self, v: &Value, out: &mut Vec<Event>) {
        let Some(msg) = v.get("message") else { return };
        match msg.get("role").and_then(Value::as_str) {
            Some("custom") => subagent_notify(&mut self.items, &mut self.background, msg, out),
            Some("user") => self
                .items
                .complete(format!("u{}", self.msg_seq), Value::Null, out),
            Some("assistant") => {
                let Some(id) = self.current_msg.take() else { return };
                let stop = msg.get("stopReason").and_then(Value::as_str).unwrap_or_default();
                if stop == "error" {
                    self.last_error = Some(
                        msg.get("errorMessage")
                            .and_then(Value::as_str)
                            .unwrap_or("error")
                            .lines()
                            .next()
                            .unwrap_or_default()
                            .to_owned(),
                    );
                } else if stop == "length" {
                    // The turn still ends done, as ACP's `max_tokens` does.
                    out.push(Event::Notice {
                        message: "Reply cut off at the model's output limit".into(),
                    });
                }
                self.items.complete(
                    id,
                    json!({
                        "provider": msg.get("provider"),
                        "model": msg.get("model"),
                        "stop_reason": stop,
                        "error": msg.get("errorMessage"),
                    }),
                    out,
                );
                if let Some(u) = msg.get("usage") {
                    add_usage(&mut self.usage, u);
                    out.push(Event::Usage(self.usage.clone()));
                }
            }
            _ => {}
        }
    }

    fn on_ui_request(&mut self, v: &Value, out: &mut Vec<Event>) {
        let id = str_field(v, "id");
        let title = str_field(v, "title");
        let (dialog, options, kind) = match v.get("method").and_then(Value::as_str) {
            Some("select") => {
                let labels: Vec<String> = v
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|o| o.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                    .unwrap_or_default();
                let options = labels
                    .iter()
                    .enumerate()
                    .map(|(i, l)| PermissionOption::new(i.to_string(), l.clone()))
                    .collect();
                (Dialog::Select(labels), options, BlockKind::Permission)
            }
            Some("confirm") => (
                Dialog::Confirm,
                vec![
                    PermissionOption::new("yes", "Yes").with_kind(PermissionOptionKind::AllowOnce),
                    PermissionOption::new("no", "No").with_kind(PermissionOptionKind::RejectOnce),
                ],
                BlockKind::Permission,
            ),
            Some("input") | Some("editor") => (Dialog::Text, vec![], BlockKind::Question),
            // notify, setStatus, setWidget, setTitle, set_editor_text: TUI decoration.
            _ => return,
        };
        let title = match v.get("message").and_then(Value::as_str) {
            Some(m) if !m.is_empty() => format!("{title}\n{m}"),
            _ => title,
        };
        let mut options: Vec<PermissionOption> = options;
        options.push(PermissionOption::new(CANCEL, "Cancel"));
        self.dialogs.insert(id.clone(), dialog);
        self.blocked = true;
        out.push(self.state(RunState::Blocked { kind }, Some(title.clone())));
        out.push(Event::PermissionRequested {
            request_id: id,
            title,
            options,
            kind,
            item_id: None,
            detail: None,
            native: v.clone(),
            approval: None,
            read_only: false,
        });
    }

    fn answer(&mut self, request_id: &str, option_id: &str) -> Result<Vec<u8>, DriverError> {
        let dialog = self
            .dialogs
            .remove(request_id)
            .ok_or_else(|| DriverError::UnknownRequest(request_id.to_owned()))?;
        self.answered.push(request_id.to_owned());
        let mut body = obj(json!({ "type": "extension_ui_response", "id": request_id }));
        match dialog {
            Dialog::Select(_) | Dialog::Confirm if option_id == CANCEL => {
                body.insert("cancelled".into(), Value::Bool(true));
            }
            Dialog::Select(labels) => {
                let label = option_id
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| labels.get(i))
                    .ok_or_else(|| DriverError::UnknownRequest(format!("{request_id}/{option_id}")))?;
                body.insert("value".into(), Value::String(label.clone()));
            }
            Dialog::Confirm => {
                body.insert("confirmed".into(), Value::Bool(option_id == "yes"));
            }
            // Free-text dialogs take the answer text as the option id.
            Dialog::Text => {
                body.insert("value".into(), Value::String(option_id.to_owned()));
            }
        }
        let mut line = Value::Object(body).to_string().into_bytes();
        line.push(b'\n');
        Ok(line)
    }

    fn prompt(&mut self, text: String, attachments: &[Attachment]) -> Vec<u8> {
        // A slash command with an image attached is a prompt for the model.
        if attachments.is_empty()
            && let Some(bytes) = self.builtin(&text)
        {
            return bytes;
        }
        let mut body = obj(json!({ "type": "prompt", "message": text }));
        if !attachments.is_empty() {
            let images: Vec<Value> = attachments
                .iter()
                .map(|a| json!({ "type": "image", "data": a.data, "mimeType": a.media_type }))
                .collect();
            body.insert("images".into(), Value::Array(images));
        }
        if self.streaming {
            // Like pressing Enter in pi's TUI while it works.
            body.insert("streamingBehavior".into(), Value::String("steer".into()));
        }
        self.request(body, Pending::Plain)
    }

    /// Maps pi's built-in TUI commands to RPC calls. pi would otherwise send
    /// them to the model as plain text (checked against 1.4.0).
    fn builtin(&mut self, text: &str) -> Option<Vec<u8>> {
        let rest = text.strip_prefix('/')?;
        let (name, arg) = match rest.split_once(char::is_whitespace) {
            Some((n, a)) => (n, a.trim()),
            None => (rest, ""),
        };
        if self
            .commands
            .iter()
            .any(|e| e.name == name && e.exec == Exec::Terminal)
        {
            return None;
        }
        let bytes = match (name, arg) {
            ("compact", hint) => self.compact(Some(hint).filter(|h| !h.is_empty())),
            ("new", "") => self.session_switch("new_session"),
            ("clone", "") => self.session_switch("clone"),
            ("session", "") => self.simple("get_session_stats"),
            ("tree", "") => self.simple("get_tree"),
            ("copy", "") => self.simple("get_last_assistant_text"),
            ("name", name) if !name.is_empty() => self.request(
                obj(json!({ "type": "set_session_name", "name": name })),
                Pending::Plain,
            ),
            ("resume", id) if !id.is_empty() => self.request(
                obj(json!({ "type": "switch_session", "sessionPath": id })),
                Pending::SessionSwitch,
            ),
            ("model", model) if !model.is_empty() => self.set_model(model).ok()?,
            ("thinking", level) if !level.is_empty() => self.set_thinking(level),
            _ => return None,
        };
        Some(bytes)
    }

    /// Runs a palette entry. Built-in names go through `builtin` or a
    /// panel; pi expands the rest.
    fn invoke(&mut self, name: &str, args: &str) -> Result<Vec<u8>, DriverError> {
        let name = name.trim_start_matches('/');
        let entry = self.commands.iter().find(|e| e.name == name);
        if entry.is_some_and(|e| e.exec == Exec::Terminal) {
            return Err(DriverError::Unsupported {
                harness: Harness::Pi,
                what: "this command outside its terminal UI",
            });
        }
        let (verb, rest) = split_verb(args);
        Ok(match (name, args) {
            // pi would send these to the model as text.
            ("model" | "thinking" | "name" | "resume", "") => {
                return Err(DriverError::MissingArgument("a value"));
            }
            ("session", "") => self.open_panel("session"),
            ("tree", "") => self.open_panel("tree"),
            ("copy", "") => self.request(
                obj(json!({ "type": "get_last_assistant_text" })),
                Pending::Panel("copy"),
            ),
            ("settings", "") => self.open_panel("settings"),
            ("settings", _) => {
                let body = match (verb, rest) {
                    ("auto-compaction", v @ ("on" | "off")) => {
                        json!({ "type": "set_auto_compaction", "enabled": v == "on" })
                    }
                    ("steering", mode) if !mode.is_empty() => {
                        json!({ "type": "set_steering_mode", "mode": mode })
                    }
                    ("follow-up", mode) if !mode.is_empty() => {
                        json!({ "type": "set_follow_up_mode", "mode": mode })
                    }
                    _ => return Err(DriverError::InvalidOption(args.to_owned())),
                };
                self.request(obj(body), Pending::PanelAction("settings"))
            }
            ("fork", "") => self.open_panel("fork"),
            ("fork", entry) => self.request(
                obj(json!({ "type": "fork", "entryId": entry })),
                Pending::SessionSwitch,
            ),
            ("resume", id) => self.request(
                obj(json!({ "type": "switch_session", "sessionPath": id })),
                Pending::Plain,
            ),
            ("export", path) => {
                let mut body = obj(json!({ "type": "export_html" }));
                if !path.is_empty() {
                    body.insert("outputPath".into(), Value::String(path.to_owned()));
                }
                self.request(body, Pending::Plain)
            }
            (name, "") => self.prompt(format!("/{name}"), &[]),
            (name, args) => self.prompt(format!("/{name} {args}"), &[]),
        })
    }

    fn open_panel(&mut self, id: &'static str) -> Vec<u8> {
        let kind = match id {
            "session" => "get_session_stats",
            "settings" => "get_state",
            "fork" => "get_fork_messages",
            "tree" => "get_tree",
            _ => return Vec::new(),
        };
        self.request(obj(json!({ "type": kind })), Pending::Panel(id))
    }

    fn compact(&mut self, hint: Option<&str>) -> Vec<u8> {
        let mut body = obj(json!({ "type": "compact" }));
        if let Some(h) = hint {
            body.insert("customInstructions".into(), Value::String(h.to_owned()));
        }
        self.request(body, Pending::Plain)
    }

    fn set_model(&mut self, value: &str) -> Result<Vec<u8>, DriverError> {
        let (provider, model) = value.split_once('/').ok_or(DriverError::Unsupported {
            harness: Harness::Pi,
            what: "a model id without a provider (use provider/model)",
        })?;
        Ok(self.request(
            obj(json!({ "type": "set_model", "provider": provider, "modelId": model })),
            Pending::Plain,
        ))
    }

    fn set_thinking(&mut self, level: &str) -> Vec<u8> {
        self.request(
            obj(json!({ "type": "set_thinking_level", "level": level })),
            Pending::SetThinking(level.to_owned()),
        )
    }
}

impl Driver for PiDriver {
    fn harness(&self) -> Harness {
        Harness::Pi
    }

    fn snapshot(&self) -> Option<Value> {
        serde_json::to_value(self).ok()
    }

    fn launch(&self, resume: Option<&str>) -> LaunchSpec {
        Harness::Pi.launch(resume)
    }

    fn handshake(&mut self) -> Vec<u8> {
        let mut out = Vec::new();
        for kind in [
            "get_state",
            "get_commands",
            "get_available_models",
            "get_available_thinking_levels",
            "get_session_stats",
        ] {
            let req = self.simple(kind);
            out.extend(req);
        }
        out
    }

    /// pi's handshake is read-only queries, so a joining client repeats it.
    fn attach_handshake(&mut self) -> Vec<u8> {
        self.handshake()
    }

    fn on_output(&mut self, bytes: &[u8]) -> Vec<Event> {
        let mut out = Vec::new();
        for frame in self.framer.feed(bytes) {
            match frame {
                Frame::Line(line) => match serde_json::from_str::<Value>(&line) {
                    Ok(v) => self.handle(v, &mut out),
                    // stdout carries only JSONL, so any other line is pi's
                    // stderr, which the launch script appends to the same
                    // log (see `Protocol::stderr_in_log`).
                    Err(_) => out.extend(stderr_notice(&line)),
                },
                Frame::Oversized => out.push(Event::Unrecognized {
                    raw: "<oversized record dropped>".into(),
                }),
                Frame::InvalidUtf8 => out.push(Event::Unrecognized {
                    raw: "<invalid UTF-8 record dropped>".into(),
                }),
            }
        }
        out
    }

    fn command(&mut self, cmd: Command) -> Result<Vec<u8>, DriverError> {
        Ok(match cmd {
            Command::Prompt {
                text, attachments, ..
            } => {
                validate_attachments(&attachments)?;
                if self.session_switching() {
                    self.queued_prompts.push((text, attachments));
                    return Ok(Vec::new());
                }
                self.prompt(text, &attachments)
            }
            Command::Interrupt => self.simple("abort"),
            Command::Compact { hint } => self.compact(hint.as_deref()),
            Command::New => self.session_switch("new_session"),
            // pi's `fork` branches from an earlier entry; `clone` copies the
            // current branch into a new session, which is ACC's "fork".
            Command::Fork => self.session_switch("clone"),
            Command::Rename { name } => self.request(
                obj(json!({ "type": "set_session_name", "name": name })),
                Pending::Plain,
            ),
            Command::Review => {
                return Err(DriverError::Unsupported {
                    harness: Harness::Pi,
                    what: "review",
                });
            }
            Command::Shell { command } => {
                self.request(obj(json!({ "type": "bash", "command": command })), Pending::Plain)
            }
            Command::SetOption { id, value } => match id {
                OptionId::Model => self.set_model(&value)?,
                OptionId::Effort => self.set_thinking(&value),
                OptionId::Mode | OptionId::Permission => {
                    return Err(DriverError::Unsupported {
                        harness: Harness::Pi,
                        what: "modes or permission settings",
                    });
                }
            },
            Command::AnswerPermission {
                request_id,
                option_id,
            } => self.answer(&request_id, &option_id)?,
            Command::Invoke { name, args } => self.invoke(name.trim_start_matches('/'), args.trim())?,
            Command::Refresh => self.handshake(),
            Command::Authenticate { .. } => {
                return Err(DriverError::Unsupported {
                    harness: Harness::Pi,
                    what: "authenticate",
                });
            }
            Command::Handoff { .. } => {
                return Err(DriverError::Unsupported {
                    harness: Harness::Pi,
                    what: "handoff without a relaunch",
                });
            }
            Command::SwitchAccount { .. } => {
                return Err(DriverError::Unsupported {
                    harness: Harness::Pi,
                    what: "an account switch without a relaunch",
                });
            }
        })
    }

    fn poll_transmit(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.outgoing)
    }

    fn commands(&self) -> &[CommandEntry] {
        &self.commands
    }

    fn options(&self) -> &[OptionDef] {
        &self.options
    }
}

#[cfg(test)]
mod tests;
