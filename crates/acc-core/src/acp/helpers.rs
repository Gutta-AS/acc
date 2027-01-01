//! Stateless ACP protocol translation, permission normalization, command
//! parsing, and error formatting helpers.

use serde_json::{Value, json};

use crate::command::{Attachment, CommandEntry, CommandInput, CommandSource, Exec, OptionId};
use crate::event::{Approval, ApprovedBy, AuthMethod, Event, ItemId, ItemKind, Plan, TerminalAuth, Usage};
use crate::harness::Harness;
use crate::image::{self, ImageRef};
use crate::item::ItemFeed;
use crate::wire::str_at;

pub(super) fn yes() -> bool {
    true
}

/// One entry of `initialize`'s `authMethods`, with the
/// `_meta["terminal-auth"]` hint Copilot (and Zed's convention) adds.
pub(super) fn auth_method(m: &Value) -> Option<AuthMethod> {
    let id = m.get("id")?.as_str()?.to_owned();
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let terminal = m.pointer("/_meta/terminal-auth").and_then(|t| {
        Some(TerminalAuth {
            command: text(t, "command")?,
            args: t
                .get("args")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|a| a.as_str().map(str::to_owned))
                .collect(),
            env: t
                .get("env")
                .and_then(Value::as_object)
                .into_iter()
                .flatten()
                .filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned())))
                .collect(),
            label: text(t, "label"),
        })
    });
    Some(AuthMethod {
        name: text(m, "name").unwrap_or_else(|| id.clone()),
        description: text(m, "description"),
        terminal,
        id,
    })
}

/// Reads `auth_methods` from snapshots taken before they were typed, when
/// they were `(id, name)` pairs.
pub(super) fn auth_methods_compat<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Vec<AuthMethod>, D::Error> {
    #[derive(serde::Deserialize)]
    #[serde(untagged)]
    enum Stored {
        Typed(AuthMethod),
        Pair(String, String),
    }
    let stored: Vec<Stored> = serde::Deserialize::deserialize(d)?;
    Ok(stored
        .into_iter()
        .map(|m| match m {
            Stored::Typed(m) => m,
            Stored::Pair(id, name) => AuthMethod {
                id,
                name,
                description: None,
                terminal: None,
            },
        })
        .collect())
}

/// Built-in TUI slash commands ACP does not list (or under-lists).
pub(super) fn static_builtins(harness: Harness) -> Vec<CommandEntry> {
    let term = |name: &str, description: &str| CommandEntry {
        name: name.into(),
        description: description.into(),
        arg_hint: None,
        source: CommandSource::Builtin,
        exec: Exec::Terminal,
        input: CommandInput::None,
    };
    match harness {
        Harness::Cursor => vec![
            term("ask", "Toggle ask mode (Q&A, read-only)"),
            term("btw", "Ask on the side without disrupting the main chat"),
            term("clear", "Start a new chat session"),
            term("config", "Configure CLI settings interactively"),
            term("copy", "Copy a previous message to the clipboard"),
            term("copy-conversation-id", "Copy current conversation ID"),
            term("copy-request-id", "Copy last request ID"),
            term("debug", "Toggle debug mode"),
            term("exit", "Exit"),
            term("fork", "Fork the current chat into a new session"),
            term("goal", "Start a durable goal that continues while idle"),
            term("logout", "Sign out from Cursor"),
            term("logs", "Show the current debug log file path"),
            term("mcp", "Manage MCP servers"),
            term("model", "Select model"),
            term("plan", "Create a plan or show the existing plan"),
            term("plugin", "Manage plugins"),
            term("quit", "Exit"),
            term("rewind", "Jump back to a previous message"),
            term("summarize", "Summarize the conversation to free context"),
            term("team", "Switch the active team"),
            term("update", "Update Cursor Agent"),
        ],
        Harness::Opencode => vec![
            CommandEntry {
                source: CommandSource::Builtin,
                exec: Exec::Text,
                ..CommandEntry::rpc("compact", "Summarize the conversation to free context", None, "")
            },
            term("new", "Start a new session"),
            term("sessions", "Browse sessions"),
            term("model", "Select model"),
            term("agent", "Select agent / mode"),
            term("theme", "Change theme"),
            term("editor", "Open external editor"),
            term("help", "Show help"),
            term("exit", "Exit"),
            term("share", "Share the session"),
            term("export", "Export the session"),
            term("undo", "Undo the last message"),
            term("redo", "Redo an undone message"),
        ],
        _ => Vec::new(),
    }
}

pub(super) fn normalize_permission(harness: Harness, raw: &str) -> String {
    let p = raw.trim().to_ascii_lowercase();
    match harness {
        Harness::Cursor => match p.as_str() {
            "yolo" | "force" | "unrestricted" | "run-everything" | "bypass" => "yolo".into(),
            "auto-review" | "auto_review" | "auto" => "auto-review".into(),
            _ => "default".into(),
        },
        Harness::Opencode => {
            if crate::harness::opencode_auto(Some(&p)) {
                "auto".into()
            } else {
                "default".into()
            }
        }
        // agy's session modes; anything unrecognised stays on `default`
        // (ask first) rather than falling through to the agent's own
        // default, which is Auto since 1.5.7.
        Harness::Antigravity => match p.as_str() {
            "auto" | "yolo" | "allow_all" | "allow-all" | "bypass" | "unrestricted" => "auto".into(),
            "accept-edits" | "accept_edits" | "acceptedits" | "edits" => "accept-edits".into(),
            _ => "default".into(),
        },
        // Mistral Vibe's approval policies (`ask`, `accept-edits`,
        // `smart-approve`, `auto-approve`), exposed as ACP mode config options.
        Harness::Vibe => match p.as_str() {
            "auto-approve" | "auto_approve" | "yolo" | "force" | "unrestricted" | "run-everything"
            | "bypass" | "bypasspermissions" | "allow-all" | "allow_all" => "auto-approve".into(),
            "smart-approve" | "smart_approve" | "smart" | "auto" => "smart-approve".into(),
            "accept-edits" | "accept_edits" | "acceptedits" | "edits" => "accept-edits".into(),
            "ask" | "default" => "ask".into(),
            _ => raw.to_owned(),
        },
        _ => raw.to_owned(),
    }
}

/// Palette names for option pickers.
pub(super) const OPTION_COMMANDS: [(OptionId, &str, &str); 4] = [
    (OptionId::Model, "model", "Choose the model"),
    (OptionId::Effort, "effort", "Choose reasoning effort"),
    (OptionId::Mode, "mode", "Choose the agent mode"),
    (
        OptionId::Permission,
        "permissions",
        "Choose what the agent may do without asking",
    ),
];

pub(super) fn prompt_blocks(text: &str, attachments: &[Attachment]) -> Vec<Value> {
    let mut prompt = Vec::new();
    if !text.is_empty() || attachments.is_empty() {
        prompt.push(json!({ "type": "text", "text": text }));
    }
    for a in attachments {
        prompt.push(json!({ "type": "image", "mimeType": a.media_type, "data": a.data }));
    }
    prompt
}

/// Whether the launch system prompt goes ahead of a new session's first
/// prompt, for agents that take no `systemPrompt`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Injection {
    /// The agent takes `systemPrompt`, or there is none.
    #[default]
    No,
    /// It goes in a prompt, and the session has had it.
    Yes,
    /// It goes in a prompt, and the next `session/prompt` carries it.
    Due,
}

/// A new session's first prompt text, with the launch system prompt ahead
/// of it, for agents that take no `systemPrompt`.
pub(super) fn inject_system_prompt(system: &str, text: &str) -> String {
    format!("<system-prompt>\n{system}\n</system-prompt>\n\n{text}")
}

/// `text` without the system prompt [`inject_system_prompt`] put ahead of
/// it, so a replayed or repeated first prompt shows as the user wrote it.
pub(super) fn strip_system_prompt<'a>(system: &str, text: &'a str) -> &'a str {
    let head = inject_system_prompt(system, "");
    text.strip_prefix(head.as_str()).unwrap_or(text)
}

/// `native` holds the prompt's image refs ([`image::native`]).
pub(super) fn push_prompt(items: &mut ItemFeed, id: ItemId, text: &str, native: Value, out: &mut Vec<Event>) {
    items.start(id.clone(), ItemKind::UserMessage, None, native, out);
    items.delta(id.clone(), text.to_owned(), out);
    items.complete(id, Value::Null, out);
}

/// Reports the `usage` of a `session/prompt` reply, if it has one.
pub(super) fn push_usage(r: &Value, out: &mut Vec<Event>) {
    if let Some(u) = r.get("usage").filter(|u| u.is_object()) {
        let n = |k: &str| u.get(k).and_then(Value::as_u64);
        out.push(Event::Usage(Usage {
            input_tokens: n("inputTokens"),
            output_tokens: n("outputTokens"),
            cache_read_tokens: n("cachedReadTokens"),
            cache_write_tokens: n("cachedWriteTokens"),
            ..Usage::default()
        }));
    }
}

pub(super) fn attachment_refs(attachments: &[Attachment]) -> Value {
    image::native(
        &attachments
            .iter()
            .map(ImageRef::of_attachment)
            .collect::<Vec<_>>(),
    )
}

/// JSON-RPC ids may be strings or numbers; both map to one string key.
pub(super) fn id_key(id: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// A tool call whose result says its work goes on: opencode 2.3's
/// background subagents (`rawOutput.metadata.status: "running"`).
pub(super) fn runs_in_background(update: &Value) -> bool {
    update
        .pointer("/rawOutput/metadata/status")
        .and_then(Value::as_str)
        == Some("running")
}

pub(super) fn is_final(update: &Value) -> bool {
    matches!(
        update.get("status").and_then(Value::as_str),
        Some("completed" | "failed")
    )
}

/// `_meta.antigravity.autoReview` (agy 1.5.25, `auto` and `accept-edits`
/// modes), on `tool_call` and `tool_call_update` notifications and on
/// `session/request_permission`, such as
/// `{"decision": "escalated", "mode": "accept-edits", "trigger": {"type": "default_fallback"}}`.
/// An escalated call waits on the user; an approving verdict was the
/// agent's own (not yet seen: the recorded `auto` sessions carried none on
/// the calls agy let through). A decision ACC doesn't know is left out.
pub(super) fn auto_review(v: &Value) -> Option<Approval> {
    let review = v.pointer("/_meta/antigravity/autoReview")?;
    let approved_by = match review.get("decision").and_then(Value::as_str)? {
        "escalated" | "escalate" | "ask" => ApprovedBy::User,
        "approved" | "approve" | "auto_approved" | "allowed" | "allow" => ApprovedBy::Agent,
        _ => return None,
    };
    let trigger = review.get("trigger");
    Some(Approval {
        approved_by,
        trigger: trigger
            .and_then(|t| t.get("type").and_then(Value::as_str).or_else(|| t.as_str()))
            .map(str::to_owned),
        mode: str_at(review, "mode").map(str::to_owned),
    })
}

/// A tool call without an empty `rawInput` (`{}`, or none yet), so it
/// doesn't hide the input an earlier update reported.
pub(super) fn without_empty_input(tool: &Value) -> Value {
    let mut v = tool.clone();
    let empty = v
        .get("rawInput")
        .is_some_and(|i| i.is_null() || i.as_object().is_some_and(serde_json::Map::is_empty));
    if empty && let Some(o) = v.as_object_mut() {
        o.remove("rawInput");
    }
    v
}

/// The update without its `sessionUpdate` discriminator, for `extensions`.
pub(super) fn strip_tag(update: &Value) -> Value {
    let mut v = update.clone();
    if let Some(o) = v.as_object_mut() {
        o.remove("sessionUpdate");
    }
    v
}

/// A `plan_update`'s plan: `items` (entries) or `markdown`, keyed by its
/// `planId`. `None` for a plan without an id or of a type acc doesn't know.
pub(super) fn plan_update(update: &Value) -> Option<Plan> {
    let plan = update.get("plan")?;
    let id = str_at(plan, "planId")?.to_owned();
    match str_at(plan, "type")? {
        "items" => Some(Plan {
            id: Some(id),
            ..Plan::from_list(plan.get("entries"), "content")
        }),
        "markdown" => Some(Plan {
            id: Some(id),
            markdown: Some(str_at(plan, "content")?.to_owned()),
            path: str_at(plan, "path").map(str::to_owned),
            ..Plan::default()
        }),
        _ => None,
    }
}

/// The sessions a tool call's `session` content items name (schema 1.34).
pub(super) fn session_refs(update: &Value) -> Vec<String> {
    update
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|c| str_at(c, "type") == Some("session"))
        .filter_map(|c| str_at(c, "sessionId").map(str::to_owned))
        .collect()
}

/// The text of a text content block.
pub(super) fn block_text(block: &Value) -> Option<&str> {
    (str_at(block, "type") == Some("text"))
        .then(|| block.get("text").and_then(Value::as_str))
        .flatten()
}

pub(super) fn native(kind: &str, update: &Value) -> Event {
    Event::Native {
        kind: kind.to_owned(),
        payload: strip_tag(update),
    }
}

/// `availableCommands` entries; ACP doesn't say which are built in or skills.
pub(super) fn parse_commands(list: Option<&Value>) -> Vec<CommandEntry> {
    list.and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let name = c.get("name")?.as_str()?.trim_start_matches('/').to_owned();
            Some(CommandEntry {
                description: c
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned(),
                arg_hint: c
                    .get("input")
                    .and_then(|i| i.get("hint"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                source: CommandSource::Builtin,
                exec: Exec::Text,
                input: CommandInput::None,
                name,
            })
        })
        .collect()
}

/// Says that a quota is reached, unless the agent's own text already names
/// the quota: "Quota reached: Weekly limit reached".
pub(super) fn quota_reached(message: String) -> String {
    if message.to_lowercase().contains("quota") {
        message
    } else {
        format!("Quota reached: {message}")
    }
}

/// Appends the provider's HTTP status and when to try again, when an error's
/// `data` carries them, so a rate-limited turn reads "Rate limit reached
/// (429), retry in 60 s". opencode sends `status` and `retryAfterMs`, the
/// quotas-and-limits RFD `resetsAt`; the reset time wins if both are there.
pub(super) fn with_provider_detail(mut message: String, data: Option<&Value>) -> String {
    let Some(data) = data else { return message };
    if let Some(status) = data.get("status").and_then(Value::as_u64) {
        message.push_str(&format!(" ({status})"));
    }
    if let Some(at) = str_at(data, "resetsAt").and_then(reset_time) {
        message.push_str(&format!(", resets {at}"));
    } else if let Some(ms) = data
        .get("retryAfterMs")
        .and_then(Value::as_f64)
        .filter(|ms| *ms > 0.0)
    {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let secs = (ms / 1000.0).ceil() as u64;
        message.push_str(&format!(", retry in {}", delay(secs)));
    }
    message
}

/// A delay to read: seconds below two minutes, then hours and minutes,
/// rounded up so a retry is never early.
pub(super) fn delay(secs: u64) -> String {
    if secs < 120 {
        return format!("{secs} s");
    }
    let mins = secs.div_ceil(60);
    match (mins / 60, mins % 60) {
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m} min"),
    }
}

/// An RFC 3339 time to the minute, in the offset it was sent with
/// (`2026-10-06 18:00 UTC`); `None` for anything else. Absolute, since
/// drivers have no clock to count down from.
pub(super) fn reset_time(s: &str) -> Option<String> {
    let shaped = |part: &str, shape: &str| {
        part.len() == shape.len()
            && part.bytes().zip(shape.bytes()).all(|(b, want)| match want {
                b'0' => b.is_ascii_digit(),
                _ => b == want,
            })
    };
    let (date, time, rest) = (s.get(..10)?, s.get(11..19)?, s.get(19..)?);
    if !shaped(date, "0000-00-00")
        || !matches!(s.as_bytes()[10], b'T' | b't' | b' ')
        || !shaped(time, "00:00:00")
    {
        return None;
    }
    let offset = rest
        .strip_prefix('.')
        .map_or(rest, |r| r.trim_start_matches(|c: char| c.is_ascii_digit()));
    let zone = match offset {
        "Z" | "z" | "+00:00" | "-00:00" => "UTC".to_owned(),
        o if shaped(o, "+00:00") || shaped(o, "-00:00") => format!("UTC{o}"),
        _ => return None,
    };
    Some(format!("{date} {} {zone}", &time[..5]))
}
