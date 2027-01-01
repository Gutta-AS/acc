//! Subagent sessions, background tool runs, and child-session update routing
//! for [`AcpDriver`].

use serde_json::{Value, json};

use crate::event::{Event, ItemId, ItemKind, Plan};
use crate::wire::str_at;

use super::helpers::{block_text, is_final, native, session_refs, strip_tag};
use super::{AcpDriver, BackgroundRun, ChildSession, SessionMessage};

impl AcpDriver {
    /// The child conversation and Subagent item of a tool call Antigravity
    /// reports for a subagent: its id is `<child conversation id>:<call id>`
    /// under the parent's session (agy 1.5.25 sends no `subagent_update`).
    /// The child's first call claims the oldest subagent call that has no
    /// child yet, running or returned in this turn.
    pub(super) fn prefixed_child(&mut self, id: &str) -> Option<(String, ItemId)> {
        let (child, call) = id.split_once(':')?;
        let uuid = child.len() == 36 && child.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
        if !uuid || call.is_empty() {
            return None;
        }
        let item = match self.subagent_for(child, None) {
            Some(item) => item,
            None if !self.returned_subagents.is_empty() => {
                let item = self.returned_subagents.remove(0);
                self.child_sessions.insert(child.to_owned(), item.clone());
                item
            }
            None => return None,
        };
        Some((child.to_owned(), item))
    }

    /// Records a subagent tool call, so the child session that shows up
    /// next under its session can be matched to it.
    pub(super) fn note_subagent(&mut self, id: &str, session: Option<String>) {
        if self.subagent_tools.insert(id.to_owned()) {
            self.unclaimed_subagents.push((id.to_owned(), session));
        }
    }

    /// A tool call first reported without what identifies it as a subagent
    /// (opencode sends the input in a later update, Cursor 2026.10.22 starts
    /// the call while the model still writes it): report its kind once
    /// everything reported so far says so.
    pub(super) fn upgrade_to_subagent(
        &mut self,
        id: &str,
        update: &Value,
        session: Option<String>,
        out: &mut Vec<Event>,
    ) {
        if self.subagent_tools.contains(id) {
            return;
        }
        let mut seen = self.items.native(id).cloned().unwrap_or(Value::Null);
        crate::item::merge(&mut seen, update);
        if !crate::item::acp_is_subagent(&seen) {
            return;
        }
        self.note_subagent(id, session);
        self.items
            .start(id.to_owned(), ItemKind::Subagent, None, strip_tag(update), out);
    }

    /// The subagent tool call a child session runs for. opencode streams a
    /// child session's updates under the parent's session id, marked with
    /// `_meta["opencode/child-session"] = {id, parentID, depth, title}`,
    /// before the tool's result names the session: the first update claims
    /// the oldest unmatched subagent call of its parent session.
    pub(super) fn subagent_for(&mut self, child: &str, parent_session: Option<&str>) -> Option<String> {
        if let Some(item) = self.child_sessions.get(child) {
            return Some(item.clone());
        }
        let ours = |s: &Option<String>| match (s, parent_session) {
            (None, None) => true,
            (None, Some(p)) => self.session_id.as_deref() == Some(p),
            (Some(s), Some(p)) => s == p,
            (Some(_), None) => false,
        };
        // A call that already names another child session isn't this one's.
        let elsewhere = |tool: &str| {
            self.items
                .native(tool)
                .is_some_and(|n| session_refs(n).iter().any(|s| s != child))
        };
        let i = self
            .unclaimed_subagents
            .iter()
            .position(|(t, s)| ours(s) && !elsewhere(t))?;
        let (item, _) = self.unclaimed_subagents.remove(i);
        self.child_sessions.insert(child.to_owned(), item.clone());
        Some(item)
    }

    pub(super) fn on_child_update(&mut self, kind: &str, meta: &Value, update: &Value, out: &mut Vec<Event>) {
        let Some(child) = meta.get("id").and_then(Value::as_str).map(str::to_owned) else {
            return;
        };
        let parent_session = meta.get("parentID").and_then(Value::as_str);
        let Some(parent) = self.subagent_for(&child, parent_session) else {
            // No subagent call to hang it on; keep it visible as native.
            out.push(native(kind, update));
            return;
        };
        if self.background_runs.contains_key(&parent) {
            // A background subagent works on after the turn that started it.
            self.child_activity(out);
        } else if !self.replaying {
            self.working(out);
        }
        self.child_update(&child, parent, false, kind, update, out);
    }

    /// One update of a child session's own conversation, shown under its
    /// Subagent item `parent`. With `scoped`, the child's tool call and
    /// message ids are its own (schema 1.34: unique within the session), so
    /// their items are keyed `<child>/<id>`.
    pub(super) fn child_update(
        &mut self,
        child: &str,
        parent: ItemId,
        scoped: bool,
        kind: &str,
        update: &Value,
        out: &mut Vec<Event>,
    ) {
        let child = child.to_owned();
        let key = |id: &str| {
            if scoped {
                format!("{child}/{id}")
            } else {
                id.to_owned()
            }
        };
        match kind {
            "agent_message_chunk" | "agent_thought_chunk" | "user_message_chunk" => {
                let item_kind = match kind {
                    "agent_message_chunk" => ItemKind::AgentMessage,
                    "agent_thought_chunk" => ItemKind::Reasoning,
                    _ => ItemKind::UserMessage,
                };
                let message_id = update.get("messageId").and_then(Value::as_str).map(key);
                let message_id = message_id.as_deref();
                let same = self
                    .child_open
                    .get(&child)
                    .is_some_and(|(id, k)| *k == item_kind && message_id.is_none_or(|m| m == id));
                if !same {
                    self.close_child_item(&child, out);
                    let id = message_id.map_or_else(
                        || {
                            self.item_seq += 1;
                            format!("item-{}", self.item_seq)
                        },
                        str::to_owned,
                    );
                    self.items
                        .start(id.clone(), item_kind, Some(parent.clone()), Value::Null, out);
                    self.child_open.insert(child.clone(), (id, item_kind));
                }
                let Some((id, _)) = self.child_open.get(&child) else {
                    return;
                };
                let content = update.get("content").unwrap_or(&Value::Null);
                match content.get("text").and_then(Value::as_str) {
                    Some(text) if content.get("type").and_then(Value::as_str) == Some("text") => {
                        if item_kind == ItemKind::AgentMessage
                            && let Some(run) = self.background_runs.get_mut(&parent)
                        {
                            if run.message.as_ref() != Some(id) {
                                run.message = Some(id.clone());
                                run.report.clear();
                            }
                            run.report.push_str(text);
                        }
                        self.items.delta(id.clone(), text.to_owned(), out);
                    }
                    _ => self.items.update(id.clone(), content.clone(), out),
                }
            }
            "tool_call" | "tool_call_update" => {
                let Some(id) = update.get("toolCallId").and_then(Value::as_str).map(key) else {
                    out.push(native(kind, update));
                    return;
                };
                let id = id.as_str();
                self.resolve_permissions_for(id, update, out);
                let before = self.reviewed(id);
                if self.open_tools.contains(id) {
                    self.upgrade_to_subagent(id, update, Some(child.clone()), out);
                    if !is_final(update) {
                        self.items.update(id.to_owned(), strip_tag(update), out);
                    }
                } else {
                    self.start_tool(id.to_owned(), update, Some((child, parent)), out);
                }
                self.note_approval(id, before, self.approval_of(update), out);
                self.note_session_refs(id, update);
                self.finish_tool_if_done(id, update, out);
            }
            // The child's to-do list, as its Subagent item's plan.
            "plan" => out.push(Event::Plan(
                Plan::from_list(update.get("entries"), "content").with_parent(Some(parent)),
            )),
            // Usage and the rest of a child session are its own.
            _ => out.push(native(kind, update)),
        }
    }

    /// An update a child session announced with `subagent_update` sends
    /// under its own id: its conversation, its own children, and messages
    /// between sessions.
    pub(super) fn on_announced_child_update(&mut self, child: &str, update: &Value, out: &mut Vec<Event>) {
        let kind = update.get("sessionUpdate").and_then(Value::as_str).unwrap_or("");
        match kind {
            "subagent_update" => return self.on_subagent_update(child, update, out),
            "session_message" | "session_message_chunk" => {
                return self.on_session_message(child, kind, update, out);
            }
            _ => {}
        }
        let Some(item) = self.subagents.get(child).map(|c| c.item.clone()) else {
            return;
        };
        self.child_activity(out);
        self.child_update(child, item, true, kind, update, out);
    }

    /// A child's activity. A child can work on after the parent's turn
    /// ended, reporting its own state on its Subagent item, so it marks the
    /// parent working only during a turn; outside one it only clears a
    /// permission it was blocked on once that was answered.
    pub(super) fn child_activity(&mut self, out: &mut Vec<Event>) {
        if self.replaying {
            return;
        }
        if self.turn_open {
            self.working(out);
        } else {
            self.unblock(out);
        }
    }

    /// `subagent_update` on session `owner`: announces the child it names,
    /// or patches what is known about it (title, description, work state,
    /// directories). A new child takes the oldest unclaimed subagent tool
    /// call of its parent session as its item, or gets one of its own.
    pub(super) fn on_subagent_update(&mut self, owner: &str, update: &Value, out: &mut Vec<Event>) {
        let Some(child) = str_at(update, "sessionId").map(str::to_owned) else {
            out.push(native("subagent_update", update));
            return;
        };
        if child == owner || self.session_id.as_deref() == Some(child.as_str()) {
            out.push(native("subagent_update", update));
            return;
        }
        let announced = !self.subagents.contains_key(&child);
        if announced {
            let (item, own_item) = match self.subagent_for(&child, Some(owner)) {
                Some(item) => (item, false),
                None => (format!("subagent:{child}"), true),
            };
            self.child_sessions.insert(child.clone(), item.clone());
            self.subagents.insert(
                child.clone(),
                ChildSession {
                    parent: owner.to_owned(),
                    item,
                    own_item,
                    idle: false,
                    record: json!({ "sessionId": child }),
                },
            );
        }
        let Some(sub) = self.subagents.get_mut(&child) else {
            return;
        };
        // Every field but `sessionId` is a patch: `null` clears it.
        if let (Value::Object(record), Some(fields)) = (&mut sub.record, update.as_object()) {
            for (k, v) in fields {
                match k.as_str() {
                    "sessionUpdate" | "sessionId" | "_meta" => {}
                    _ if v.is_null() => {
                        record.remove(k);
                    }
                    _ => {
                        record.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        self.show_subagent(&child, announced, out);
    }

    /// Reports a child's record on its Subagent item. An item of its own
    /// follows the child's work state: it completes when the child goes
    /// idle and starts again when it gets more work. A subagent tool call
    /// keeps its own lifecycle and only takes the record.
    pub(super) fn show_subagent(&mut self, child: &str, announced: bool, out: &mut Vec<Event>) {
        let Some(sub) = self.subagents.get(child) else {
            return;
        };
        let (item, own_item, was_idle) = (sub.item.clone(), sub.own_item, sub.idle);
        let state = sub
            .record
            .pointer("/state/state")
            .and_then(Value::as_str)
            .map(str::to_owned);
        let stop = sub.record.pointer("/state/stopReason").and_then(Value::as_str);
        let mut native = json!({ "subagent": sub.record });
        if stop == Some("error") {
            native["status"] = json!("error");
        }
        let parent = self.child_sessions.get(&sub.parent).cloned();
        if !own_item {
            self.items.update(item, native, out);
            return;
        }
        let idle = match state.as_deref() {
            Some("idle") => true,
            Some("running" | "requires_action") => false,
            _ => was_idle,
        };
        if announced || (was_idle && !idle) {
            self.items
                .start(item.clone(), ItemKind::Subagent, parent, native.clone(), out);
            if idle {
                self.items.complete(item, native, out);
            }
        } else if idle && !was_idle {
            self.close_child_item(child, out);
            self.items.complete(item, native, out);
        } else {
            self.items.update(item, native, out);
        }
        if let Some(sub) = self.subagents.get_mut(child) {
            sub.idle = idle;
        }
    }

    /// `session_message` / `session_message_chunk` in the transcript of
    /// session `transcript`: a message between sessions. One from a parent
    /// to its child becomes the child's `prompt`, one back from the child
    /// its `report`, both on the child's Subagent item. Others, and ones
    /// whose participants aren't known yet, stay native.
    pub(super) fn on_session_message(
        &mut self,
        transcript: &str,
        kind: &str,
        update: &Value,
        out: &mut Vec<Event>,
    ) {
        let Some(message_id) = str_at(update, "messageId") else {
            out.push(native(kind, update));
            return;
        };
        let msg = self
            .session_messages
            .entry(transcript.to_owned())
            .or_default()
            .entry(message_id.to_owned())
            .or_default();
        if kind == "session_message" {
            // Omitted leaves a field as it was; `null` clears it.
            for (key, slot) in [
                ("senderSessionId", &mut msg.sender),
                ("recipientSessionId", &mut msg.recipient),
            ] {
                if let Some(v) = update.get(key) {
                    *slot = v.as_str().map(str::to_owned);
                }
            }
            match update.get("content") {
                None => {}
                Some(Value::Array(blocks)) => msg.text = blocks.iter().filter_map(block_text).collect(),
                Some(_) => msg.text.clear(),
            }
        } else if let Some(text) = update.get("content").and_then(block_text) {
            msg.text.push_str(text);
        }
        let msg = msg.clone();
        let Some((child, field)) = self.message_role(transcript, &msg) else {
            out.push(native(kind, update));
            return;
        };
        if let Some(Value::Object(record)) = self.subagents.get_mut(&child).map(|c| &mut c.record) {
            record.insert(field.to_owned(), Value::String(msg.text));
        }
        self.show_subagent(&child, false, out);
    }

    /// Which child a session-directed message is about, and whether it is
    /// that child's `prompt` (from its parent) or `report` (to its parent).
    /// The sender is never guessed: a message without one is about nobody.
    pub(super) fn message_role(
        &self,
        transcript: &str,
        msg: &SessionMessage,
    ) -> Option<(String, &'static str)> {
        let parent_of = |s: &str| self.subagents.get(s).map(|c| c.parent.as_str());
        let (sender, recipient) = (msg.sender.as_deref(), msg.recipient.as_deref());
        // Incoming in the child, from its parent; or outgoing in the parent.
        if let Some(s) = sender
            && let Some(child) = [Some(transcript), recipient]
                .into_iter()
                .flatten()
                .find(|c| parent_of(c) == Some(s))
        {
            return Some((child.to_owned(), "prompt"));
        }
        // Incoming in the parent from its child; or outgoing in the child.
        if let Some(s) = sender
            && let Some(p) = parent_of(s)
            && (p == transcript || recipient == Some(p))
        {
            return Some((s.to_owned(), "report"));
        }
        None
    }

    /// A tool call that names a child session (`session` content, schema
    /// 1.34) that already has its item is no longer free for another child
    /// to claim.
    pub(super) fn note_session_refs(&mut self, id: &str, update: &Value) {
        let taken = session_refs(update)
            .iter()
            .any(|c| self.child_sessions.get(c).is_some_and(|item| item != id));
        if taken {
            self.unclaimed_subagents.retain(|(t, _)| t != id);
        }
    }

    /// The item key of tool call `tool_call_id` in session `sid`: scoped to
    /// the child when the session is an announced child, and the child.
    pub(super) fn scoped_tool(
        &self,
        sid: Option<&str>,
        tool_call_id: &str,
    ) -> (String, Option<(String, ItemId)>) {
        match sid.and_then(|s| self.subagents.get(s).map(|c| (s, c))) {
            Some((s, c)) => (
                format!("{s}/{tool_call_id}"),
                Some((s.to_owned(), c.item.clone())),
            ),
            None => (tool_call_id.to_owned(), None),
        }
    }

    pub(super) fn close_child_item(&mut self, child: &str, out: &mut Vec<Event>) {
        if let Some((id, _)) = self.child_open.remove(child) {
            self.items.complete(id, Value::Null, out);
        }
    }

    /// A subagent call that returned while its child runs on (opencode
    /// 2.3): its item stays running, the child's updates that follow are
    /// shown under it, and it completes with the child's last message once
    /// the child goes quiet. The call's own result only says it started.
    pub(super) fn run_in_background(&mut self, id: &str, update: &Value, out: &mut Vec<Event>) {
        let raw_output = update.get("rawOutput").cloned().unwrap_or(Value::Null);
        if let Some(child) = raw_output.pointer("/metadata/sessionID").and_then(Value::as_str) {
            self.child_sessions
                .entry(child.to_owned())
                .or_insert_with(|| id.to_owned());
        }
        self.unclaimed_subagents.retain(|(t, _)| t != id);
        let mut patch = strip_tag(update);
        if let Some(o) = patch.as_object_mut() {
            o.remove("content");
            o.remove("status");
        }
        self.items.update(id.to_owned(), patch, out);
        self.background_runs.insert(
            id.to_owned(),
            BackgroundRun {
                raw_output,
                ..BackgroundRun::default()
            },
        );
    }

    /// Completes the background subagents (see [`Self::run_in_background`])
    /// with their child's last message as the report.
    pub(super) fn finish_background_runs(&mut self, out: &mut Vec<Event>) {
        for (id, run) in std::mem::take(&mut self.background_runs) {
            let children: Vec<String> = self
                .child_sessions
                .iter()
                .filter(|(_, item)| **item == id)
                .map(|(c, _)| c.clone())
                .collect();
            for child in children {
                self.close_child_item(&child, out);
            }
            let mut raw_output = run.raw_output;
            if let Some(m) = raw_output.get_mut("metadata").and_then(Value::as_object_mut) {
                m.insert("status".into(), json!("completed"));
            }
            let mut done = json!({ "rawOutput": raw_output });
            if !run.report.is_empty() {
                done["content"] =
                    json!([{ "type": "content", "content": { "type": "text", "text": run.report } }]);
            }
            self.items.complete(id, done, out);
        }
    }
}
