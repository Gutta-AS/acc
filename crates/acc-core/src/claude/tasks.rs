//! Claude's task list (`TaskCreate` / `TaskUpdate`, which replaced
//! `TodoWrite` in 2.1.3xx), kept whole so each change can go out as an
//! [`Event::Plan`](crate::event::Event::Plan).
//!
//! A `TaskCreate` call names the task (`subject`, `description`,
//! `activeForm`); its result carries the id (`tool_use_result.task.id`, and
//! "Task #N created" in the text). A `TaskUpdate` call names `taskId` and
//! the fields it changes (`status` may be `deleted`); its result says
//! `success`. The list is the session's, shared with its subagents, so it
//! is the main conversation's plan. `-p` only offers the tools when they
//! are named in `--allowedTools`.

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::event::{Plan, PlanEntry, PlanStatus};
use crate::wire::{owned, str_at};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub(super) struct TaskList {
    entries: Vec<PlanEntry>,
    /// Task tool calls waiting for their result: tool-use id → (tool, input).
    calls: HashMap<String, (String, Value)>,
}

impl TaskList {
    /// Whether `tool` is one of the task tools that change the list.
    pub(super) fn tracks(tool: &str) -> bool {
        matches!(tool, "TaskCreate" | "TaskUpdate")
    }

    /// A task tool call went out; it applies once its result comes back.
    pub(super) fn call(&mut self, id: &str, tool: &str, input: &Value) {
        if Self::tracks(tool) {
            self.calls.insert(id.to_owned(), (tool.to_owned(), input.clone()));
        }
    }

    /// The result of tool call `id`: the whole list when it changed it.
    /// `result` is the frame's `tool_use_result`; `content` the block's.
    pub(super) fn result(
        &mut self,
        id: &str,
        is_error: bool,
        result: Option<&Value>,
        content: &Value,
    ) -> Option<Plan> {
        let (tool, input) = self.calls.remove(id)?;
        if is_error {
            return None;
        }
        let changed = match tool.as_str() {
            "TaskCreate" => self.create(&input, result, content),
            _ => self.update(&input, result),
        };
        changed.then(|| Plan {
            entries: self.entries.clone(),
            ..Plan::default()
        })
    }

    fn create(&mut self, input: &Value, result: Option<&Value>, content: &Value) -> bool {
        let Some(subject) = owned(input, "subject").filter(|s| !s.trim().is_empty()) else {
            return false;
        };
        let id = result
            .and_then(|r| r.pointer("/task/id"))
            .and_then(|v| {
                v.as_str()
                    .map(str::to_owned)
                    .or_else(|| v.as_u64().map(|n| n.to_string()))
            })
            .or_else(|| created_id(content));
        self.entries.push(PlanEntry {
            content: subject,
            status: PlanStatus::Pending,
            id,
            active: owned(input, "activeForm").filter(|s| !s.is_empty()),
            ..PlanEntry::default()
        });
        true
    }

    fn update(&mut self, input: &Value, result: Option<&Value>) -> bool {
        if result.and_then(|r| r.get("success")).and_then(Value::as_bool) == Some(false) {
            return false;
        }
        let Some(task) = input.get("taskId").and_then(|v| {
            v.as_str()
                .map(str::to_owned)
                .or_else(|| v.as_u64().map(|n| n.to_string()))
        }) else {
            return false;
        };
        let Some(i) = self
            .entries
            .iter()
            .position(|e| e.id.as_deref() == Some(task.as_str()))
        else {
            return false;
        };
        match str_at(input, "status") {
            Some("deleted") => {
                self.entries.remove(i);
                return true;
            }
            Some(s) => self.entries[i].status = PlanStatus::parse(Some(s)),
            None => {}
        }
        let entry = &mut self.entries[i];
        if let Some(subject) = owned(input, "subject").filter(|s| !s.trim().is_empty()) {
            entry.content = subject;
        }
        if let Some(active) = owned(input, "activeForm").filter(|s| !s.is_empty()) {
            entry.active = Some(active);
        }
        true
    }
}

/// The id in "Task #3 created successfully: …".
fn created_id(content: &Value) -> Option<String> {
    let text = match content {
        Value::String(s) => s.as_str(),
        Value::Array(blocks) => blocks.iter().find_map(|b| str_at(b, "text"))?,
        _ => return None,
    };
    let rest = text.split_once("Task #")?.1;
    let id: String = rest.chars().take_while(char::is_ascii_alphanumeric).collect();
    (!id.is_empty()).then_some(id)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn numeric_ids_and_rejected_changes() {
        let mut t = TaskList::default();
        // A numeric id in the structured result.
        t.call("a", "TaskCreate", &json!({"subject": "Build"}));
        let plan = t
            .result("a", false, Some(&json!({"task": {"id": 7}})), &Value::Null)
            .unwrap();
        assert_eq!(plan.entries[0].id.as_deref(), Some("7"));
        assert_eq!(plan.entries[0].active, None);
        // The id from a text block when the content is an array.
        t.call("b", "TaskCreate", &json!({"subject": "Test", "activeForm": ""}));
        let plan = t
            .result(
                "b",
                false,
                None,
                &json!([{"type": "text", "text": "Task #8 created successfully: Test"}]),
            )
            .unwrap();
        assert_eq!(plan.entries[1].id.as_deref(), Some("8"));
        assert_eq!(plan.entries[1].active, None, "an empty activeForm is none");
        // A task without a subject isn't one.
        t.call("c", "TaskCreate", &json!({"subject": "  "}));
        assert_eq!(t.result("c", false, None, &Value::Null), None);
        // An update the tool refused, of an unknown task, or without an id.
        t.call("d", "TaskUpdate", &json!({"taskId": 7, "status": "completed"}));
        assert_eq!(
            t.result("d", false, Some(&json!({"success": false})), &Value::Null),
            None
        );
        t.call("e", "TaskUpdate", &json!({"taskId": "99", "status": "completed"}));
        assert_eq!(t.result("e", false, None, &Value::Null), None);
        t.call("f", "TaskUpdate", &json!({"status": "completed"}));
        assert_eq!(t.result("f", false, None, &Value::Null), None);
        // A numeric taskId; the subject and activeForm change, the status stays.
        t.call(
            "g",
            "TaskUpdate",
            &json!({"taskId": 7, "subject": "Build release", "activeForm": "Building release"}),
        );
        let plan = t.result("g", false, None, &Value::Null).unwrap();
        assert_eq!(plan.entries[0].content, "Build release");
        assert_eq!(plan.entries[0].active.as_deref(), Some("Building release"));
        assert_eq!(plan.entries[0].status, PlanStatus::Pending);
        // A result for a call never seen, or seen twice.
        assert_eq!(t.result("g", false, None, &Value::Null), None);
        assert_eq!(t.result("zz", false, None, &Value::Null), None);
    }

    #[test]
    fn creates_updates_and_deletes() {
        let mut t = TaskList::default();
        t.call(
            "a",
            "TaskCreate",
            &json!({"subject": "Build", "activeForm": "Building"}),
        );
        let plan = t
            .result("a", false, Some(&json!({"task": {"id": "1"}})), &Value::Null)
            .unwrap();
        assert_eq!(plan.entries[0].id.as_deref(), Some("1"));
        assert_eq!(plan.entries[0].active.as_deref(), Some("Building"));
        // The id from the text when the structured result is missing.
        t.call("b", "TaskCreate", &json!({"subject": "Test"}));
        let plan = t
            .result("b", false, None, &json!("Task #2 created successfully: Test"))
            .unwrap();
        assert_eq!(plan.entries[1].id.as_deref(), Some("2"));
        t.call(
            "c",
            "TaskUpdate",
            &json!({"taskId": "1", "status": "in_progress"}),
        );
        let plan = t
            .result("c", false, Some(&json!({"success": true})), &Value::Null)
            .unwrap();
        assert_eq!(plan.entries[0].status, PlanStatus::InProgress);
        // A failed update changes nothing.
        t.call("d", "TaskUpdate", &json!({"taskId": "1", "status": "completed"}));
        assert_eq!(t.result("d", true, None, &Value::Null), None);
        t.call("e", "TaskUpdate", &json!({"taskId": "2", "status": "deleted"}));
        let plan = t.result("e", false, None, &Value::Null).unwrap();
        assert_eq!(plan.entries.len(), 1);
        // Other tools aren't tracked.
        t.call("f", "TaskList", &json!({}));
        assert_eq!(t.result("f", false, None, &Value::Null), None);
    }
}
