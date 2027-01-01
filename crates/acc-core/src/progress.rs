//! Where an agent is in its work, folded from the event stream.
//!
//! [`Progress`] keeps the agent's to-do list ([`Event::Plan`]) for the main
//! conversation and for each running subagent, its goal ([`Event::Goal`]),
//! and what it is doing right now ([`Activity`]): turns, finished and failed
//! actions, the newest running item and when the session was last active.
//! The activity half works on every harness, also where the agent keeps no
//! to-do list.
//!
//! [`crate::session::Session`] and [`crate::live::Session`] keep one and
//! hand it out with `progress()`; it is part of a session's snapshot.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::event::{Event, Goal, ItemId, ItemKind, ItemStatus, Plan, PlanEntry, PlanStatus};
use crate::item::ItemDetail;
use crate::state::RunState;
use crate::wire::one_line;

/// What [`crate::session::LaunchRequest::ask_for_plan`] adds to the
/// harness's system prompt.
pub const ASK_FOR_PLAN: &str = "Keep a to-do list with your plan or task tool for any work that takes more than one step: write it before you start, and update it as each step starts and finishes.";

/// Claude's to-do tools, which `claude -p` only offers when they are named
/// in `--allowedTools` (2.1.3xx replaced `TodoWrite` with them).
pub const CLAUDE_TASK_TOOLS: &str = "TaskCreate,TaskUpdate,TaskList,TaskGet";

/// `prompt` with [`ASK_FOR_PLAN`] after it when `ask`.
pub fn with_ask_for_plan(prompt: Option<&str>, ask: bool) -> Option<String> {
    match (prompt, ask) {
        (Some(p), true) => Some(format!("{p}\n\n{ASK_FOR_PLAN}")),
        (Some(p), false) => Some(p.to_owned()),
        (None, true) => Some(ASK_FOR_PLAN.to_owned()),
        (None, false) => None,
    }
}

/// Longest [`CurrentItem::label`], in characters.
const LABEL_CHARS: usize = 100;

/// A session's progress: plans, goal and activity.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Progress {
    /// What the agent works toward across turns (Codex's thread goal).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<Goal>,
    /// The main conversation's to-do list; the latest one wins. `None`
    /// until the agent writes one, and after it empties it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<Plan>,
    /// Each running subagent's to-do list, keyed by its
    /// [`ItemKind::Subagent`] item. Dropped when the subagent finishes.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub subagent_plans: BTreeMap<ItemId, Plan>,
    pub activity: Activity,
    /// Items started and not finished yet, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    running: Vec<Running>,
}

/// What the session is doing, on every harness.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activity {
    /// Turns begun so far.
    pub turns: u32,
    /// Actions (tool calls, commands, file changes, subagent runs) that
    /// finished, in the main conversation and in subagents.
    pub items_completed: u32,
    /// Actions that failed.
    pub items_failed: u32,
    /// The newest running item of the main conversation, other than the
    /// user's own message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<CurrentItem>,
    /// When the running turn began, in milliseconds since the Unix epoch;
    /// `None` between turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_started_ms: Option<u64>,
    /// When the session last did anything (an item, a plan, a goal), in
    /// milliseconds since the Unix epoch. An embedder tells a stalled turn
    /// from a busy one by how long ago this was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_activity_ms: Option<u64>,
}

/// One running item, in a line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CurrentItem {
    pub id: ItemId,
    pub kind: ItemKind,
    /// What it is doing: the command, the tool and its latest status
    /// message (else what it acts on), the files changed, the subagent's
    /// task, or "Thinking" / "Writing".
    pub label: String,
}

/// [`Progress::view`]: what a client reads, derived values included.
#[derive(Debug, Clone, Serialize)]
pub struct ProgressView<'a> {
    pub goal: Option<&'a Goal>,
    pub plan: Option<&'a Plan>,
    pub subagent_plans: &'a BTreeMap<ItemId, Plan>,
    pub activity: &'a Activity,
    pub counts: Option<PlanCounts>,
    pub percent: Option<u8>,
    pub current_step: Option<&'a PlanEntry>,
}

/// A plan's entries by status.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanCounts {
    pub completed: u32,
    pub in_progress: u32,
    pub total: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Running {
    item: CurrentItem,
    /// Not in a subagent.
    top: bool,
}

impl Progress {
    pub fn new() -> Self {
        Self::default()
    }

    /// Folds one event in. `at_ms` is when it happened as far as the caller
    /// knows: the clock for live output, the session's start for history
    /// replayed from a log. With `replay`, an item's own times win over it.
    pub fn apply(&mut self, event: &Event, at_ms: u64, replay: bool) {
        let at = |own: &Option<u64>| if replay { own.unwrap_or(at_ms) } else { at_ms };
        match event {
            Event::Plan(plan) => {
                self.touch(at_ms);
                // A Markdown plan has no entries but isn't empty.
                let empty = plan.entries.is_empty() && plan.markdown.is_none();
                match &plan.parent {
                    None => self.plan = (!empty).then(|| plan.clone()),
                    // A plan that arrives after its subagent finished has
                    // nothing left to track.
                    Some(parent) if empty || !self.is_running(parent) => {
                        self.subagent_plans.remove(parent);
                    }
                    Some(parent) => {
                        self.subagent_plans.insert(parent.clone(), plan.clone());
                    }
                }
            }
            Event::PlanRemoved { id } => {
                self.touch(at_ms);
                if self.plan.as_ref().and_then(|p| p.id.as_ref()) == Some(id) {
                    self.plan = None;
                }
            }
            Event::Goal { goal } => {
                self.touch(at_ms);
                self.goal.clone_from(goal);
            }
            Event::ItemStarted {
                id,
                kind,
                parent,
                detail,
                started_at_ms,
                ..
            } => {
                self.touch(at(started_at_ms));
                let item = CurrentItem {
                    id: id.clone(),
                    kind: *kind,
                    label: label(*kind, detail),
                };
                match self.running.iter_mut().find(|r| r.item.id == *id) {
                    Some(r) => r.item = item,
                    None => self.running.push(Running {
                        item,
                        top: parent.is_none(),
                    }),
                }
                self.recompute_current();
            }
            Event::ItemUpdated { id, detail, .. } => {
                self.touch(at_ms);
                if let Some(r) = self.running.iter_mut().find(|r| r.item.id == *id) {
                    r.item.label = label(r.item.kind, detail);
                    self.recompute_current();
                }
            }
            Event::ItemDelta { .. } => self.touch(at_ms),
            Event::ItemCompleted {
                id,
                status,
                completed_at_ms,
                ..
            } => {
                self.touch(at(completed_at_ms));
                let Some(i) = self.running.iter().position(|r| r.item.id == *id) else {
                    return;
                };
                let done = self.running.remove(i);
                if is_action(done.item.kind) {
                    match status {
                        ItemStatus::Failed => self.activity.items_failed += 1,
                        _ => self.activity.items_completed += 1,
                    }
                }
                if done.item.kind == ItemKind::Subagent {
                    self.subagent_plans.remove(id);
                }
                self.recompute_current();
            }
            Event::StateChanged(s) => match s.state {
                RunState::Working { .. } if self.activity.turn_started_ms.is_none() => {
                    self.activity.turns += 1;
                    self.activity.turn_started_ms = Some(at_ms);
                    self.touch(at_ms);
                }
                RunState::Idle | RunState::Done | RunState::Waiting | RunState::Error => {
                    self.activity.turn_started_ms = None;
                }
                RunState::Exited => self.exited(),
                _ => {}
            },
            Event::TurnCompleted => {
                self.activity.turn_started_ms = None;
                self.touch(at_ms);
            }
            Event::Exited { .. } => self.exited(),
            _ => {}
        }
    }

    /// The main plan's entries by status; `None` without a plan.
    pub fn counts(&self) -> Option<PlanCounts> {
        self.plan.as_ref().map(counts)
    }

    /// How much of the main plan is done, 0–100; `None` without a plan.
    pub fn percent(&self) -> Option<u8> {
        let c = self.counts()?;
        (c.total > 0).then(|| u8::try_from(c.completed * 100 / c.total).unwrap_or(100))
    }

    /// The main plan's entry being worked on: the first in progress, else
    /// the first still pending. `None` without a plan or once it's all done.
    pub fn current_step(&self) -> Option<&PlanEntry> {
        current_step(self.plan.as_ref()?)
    }

    /// The progress with its derived values, for embedders that hand it
    /// out as JSON (it leaves out the bookkeeping a snapshot keeps).
    pub fn view(&self) -> ProgressView<'_> {
        ProgressView {
            goal: self.goal.as_ref(),
            plan: self.plan.as_ref(),
            subagent_plans: &self.subagent_plans,
            activity: &self.activity,
            counts: self.counts(),
            percent: self.percent(),
            current_step: self.current_step(),
        }
    }

    fn is_running(&self, id: &str) -> bool {
        self.running.iter().any(|r| r.item.id == id)
    }

    fn touch(&mut self, at_ms: u64) {
        let last = &mut self.activity.last_activity_ms;
        *last = Some(last.map_or(at_ms, |l| l.max(at_ms)));
    }

    fn recompute_current(&mut self) {
        self.activity.current = self
            .running
            .iter()
            .rev()
            .find(|r| r.top && r.item.kind != ItemKind::UserMessage)
            .map(|r| r.item.clone());
    }

    /// The process is gone: nothing runs any more.
    fn exited(&mut self) {
        self.running.clear();
        self.subagent_plans.clear();
        self.activity.current = None;
        self.activity.turn_started_ms = None;
    }
}

/// `plan`'s entries by status.
pub fn counts(plan: &Plan) -> PlanCounts {
    let n = |s: PlanStatus| {
        u32::try_from(plan.entries.iter().filter(|e| e.status == s).count()).unwrap_or(u32::MAX)
    };
    PlanCounts {
        completed: n(PlanStatus::Completed),
        in_progress: n(PlanStatus::InProgress),
        total: u32::try_from(plan.entries.len()).unwrap_or(u32::MAX),
    }
}

/// `plan`'s entry being worked on: the first in progress, else the first
/// still pending.
pub fn current_step(plan: &Plan) -> Option<&PlanEntry> {
    let first = |s: PlanStatus| plan.entries.iter().find(|e| e.status == s);
    first(PlanStatus::InProgress).or_else(|| first(PlanStatus::Pending))
}

/// Something the agent does, as opposed to says.
fn is_action(kind: ItemKind) -> bool {
    !matches!(
        kind,
        ItemKind::UserMessage | ItemKind::AgentMessage | ItemKind::Reasoning
    )
}

/// One line saying what an item is doing.
pub fn label(kind: ItemKind, detail: &ItemDetail) -> String {
    let text = match detail {
        ItemDetail::Tool {
            tool,
            progress: Some(progress),
            ..
        } => format!("{tool}: {progress}"),
        ItemDetail::Tool { tool, title, .. } if title.trim().is_empty() => tool.clone(),
        ItemDetail::Tool { tool, title, .. } => format!("{tool}: {title}"),
        ItemDetail::Command { command, .. } => command.clone(),
        ItemDetail::FileChange { tool, files } if files.is_empty() => tool.clone(),
        ItemDetail::FileChange { files, .. } => files
            .iter()
            .map(|f| f.path.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        ItemDetail::Subagent {
            description,
            agent,
            tool,
            ..
        } => match (description.trim().is_empty(), agent) {
            (false, _) => description.clone(),
            (true, Some(agent)) => agent.clone(),
            (true, None) => tool.clone(),
        },
        ItemDetail::Text => match kind {
            ItemKind::Reasoning => "Thinking".into(),
            ItemKind::AgentMessage => "Writing".into(),
            ItemKind::UserMessage => "Prompt".into(),
            _ => String::new(),
        },
    };
    one_line(&text, LABEL_CHARS)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use serde_json::Value;

    use super::*;
    use crate::state::{SessionState, StateSource};

    fn state(state: RunState) -> Event {
        Event::StateChanged(SessionState {
            state,
            message: None,
            source: StateSource::Native,
            observed_at_ms: 0,
        })
    }

    fn start(id: &str, kind: ItemKind, parent: Option<&str>, detail: ItemDetail) -> Event {
        Event::ItemStarted {
            id: id.into(),
            kind,
            parent: parent.map(Into::into),
            detail,
            started_at_ms: None,
            native: Value::Null,
        }
    }

    fn command(cmd: &str) -> ItemDetail {
        ItemDetail::Command {
            tool: "Bash".into(),
            command: cmd.into(),
            cwd: None,
            output: String::new(),
            exit_code: None,
        }
    }

    fn subagent(description: &str) -> ItemDetail {
        ItemDetail::Subagent {
            tool: "Agent".into(),
            agent: None,
            description: description.into(),
            prompt: None,
            child: None,
            status: None,
            output: None,
            model: None,
            background: false,
        }
    }

    fn complete(id: &str, status: ItemStatus) -> Event {
        Event::ItemCompleted {
            id: id.into(),
            status,
            detail: ItemDetail::Text,
            completed_at_ms: None,
            native: Value::Null,
        }
    }

    fn plan(entries: &[(&str, PlanStatus)], parent: Option<&str>) -> Event {
        Event::Plan(
            Plan {
                entries: entries.iter().map(|(c, s)| PlanEntry::new(*c, *s)).collect(),
                ..Plan::default()
            }
            .with_parent(parent.map(Into::into)),
        )
    }

    #[test]
    fn a_markdown_plan_stays_until_it_is_removed() {
        let mut p = Progress::new();
        let md = Event::Plan(Plan {
            id: Some("p1".into()),
            markdown: Some("# Steps".into()),
            ..Plan::default()
        });
        p.apply(&md, 1, false);
        assert!(p.plan.is_some());
        p.apply(&Event::PlanRemoved { id: "other".into() }, 2, false);
        assert!(p.plan.is_some());
        p.apply(&Event::PlanRemoved { id: "p1".into() }, 3, false);
        assert!(p.plan.is_none());
    }

    #[test]
    fn counts_percent_and_current_step() {
        let mut p = Progress::new();
        assert_eq!((p.counts(), p.percent(), p.current_step()), (None, None, None));
        p.apply(
            &plan(
                &[
                    ("Read", PlanStatus::Completed),
                    ("Fix", PlanStatus::Pending),
                    ("Test", PlanStatus::Pending),
                    ("Ship", PlanStatus::Pending),
                ],
                None,
            ),
            1,
            false,
        );
        assert_eq!(
            p.counts(),
            Some(PlanCounts {
                completed: 1,
                in_progress: 0,
                total: 4
            })
        );
        assert_eq!(p.percent(), Some(25));
        assert_eq!(p.current_step().unwrap().content, "Fix");
        p.apply(
            &plan(
                &[
                    ("Read", PlanStatus::Completed),
                    ("Fix", PlanStatus::Completed),
                    ("Test", PlanStatus::InProgress),
                    ("Ship", PlanStatus::Pending),
                ],
                None,
            ),
            2,
            false,
        );
        assert_eq!(p.current_step().unwrap().content, "Test");
        assert_eq!(p.percent(), Some(50));
        // An empty list clears the plan.
        p.apply(&plan(&[], None), 3, false);
        assert_eq!(p.plan, None);
    }

    #[test]
    fn activity_counts_turns_actions_and_the_current_item() {
        let mut p = Progress::new();
        p.apply(&state(RunState::Working { progress: None }), 10, false);
        p.apply(&state(RunState::Working { progress: None }), 11, false);
        assert_eq!((p.activity.turns, p.activity.turn_started_ms), (1, Some(10)));
        p.apply(
            &start("u", ItemKind::UserMessage, None, ItemDetail::Text),
            12,
            false,
        );
        assert_eq!(p.activity.current, None);
        p.apply(
            &start("r", ItemKind::Reasoning, None, ItemDetail::Text),
            13,
            false,
        );
        assert_eq!(p.activity.current.as_ref().unwrap().label, "Thinking");
        p.apply(
            &start("c", ItemKind::CommandExecution, None, command("cargo test")),
            14,
            false,
        );
        assert_eq!(p.activity.current.as_ref().unwrap().label, "cargo test");
        // A subagent's own items aren't the main conversation's current item.
        p.apply(
            &start("s", ItemKind::CommandExecution, Some("x"), command("ls")),
            15,
            false,
        );
        assert_eq!(p.activity.current.as_ref().unwrap().id, "c");
        p.apply(&complete("c", ItemStatus::Failed), 16, false);
        p.apply(&complete("c", ItemStatus::Failed), 17, false);
        p.apply(&complete("s", ItemStatus::Completed), 18, false);
        p.apply(&complete("r", ItemStatus::Completed), 19, false);
        assert_eq!((p.activity.items_completed, p.activity.items_failed), (1, 1));
        assert_eq!(p.activity.current, None);
        p.apply(&Event::TurnCompleted, 20, false);
        assert_eq!(p.activity.turn_started_ms, None);
        assert_eq!(p.activity.last_activity_ms, Some(20));
        p.apply(&state(RunState::Working { progress: None }), 30, false);
        assert_eq!(p.activity.turns, 2);
    }

    #[test]
    fn replay_dates_items_by_their_own_times() {
        let mut p = Progress::new();
        let mut e = start("c", ItemKind::CommandExecution, None, command("ls"));
        if let Event::ItemStarted { started_at_ms, .. } = &mut e {
            *started_at_ms = Some(500);
        }
        p.apply(&e, 1, true);
        assert_eq!(p.activity.last_activity_ms, Some(500));
        p.apply(&complete("c", ItemStatus::Completed), 1, true);
        assert_eq!(p.activity.last_activity_ms, Some(500));
    }

    #[test]
    fn subagent_plans_live_as_long_as_their_subagent() {
        let mut p = Progress::new();
        p.apply(
            &start("a", ItemKind::Subagent, None, subagent("Survey")),
            1,
            false,
        );
        p.apply(&plan(&[("Look", PlanStatus::InProgress)], Some("a")), 2, false);
        assert_eq!(p.subagent_plans["a"].entries.len(), 1);
        assert_eq!(p.plan, None, "the main plan is untouched");
        assert_eq!(p.activity.current.as_ref().unwrap().label, "Survey");
        p.apply(&complete("a", ItemStatus::Completed), 3, false);
        assert!(p.subagent_plans.is_empty());
        assert_eq!(p.activity.items_completed, 1);
        // A late plan for a finished subagent is ignored.
        p.apply(&plan(&[("Look", PlanStatus::Completed)], Some("a")), 4, false);
        assert!(p.subagent_plans.is_empty());
    }

    #[test]
    fn goal_is_set_and_cleared() {
        let mut p = Progress::new();
        let goal = Goal {
            objective: "Make CI green".into(),
            ..Goal::default()
        };
        let set = Event::Goal {
            goal: Some(goal.clone()),
        };
        p.apply(&set, 1, false);
        assert_eq!(p.goal, Some(goal));
        let clear = Event::Goal { goal: None };
        p.apply(&clear, 2, false);
        assert_eq!(p.goal, None);
        // Both cross as JSON (a log line, a snapshot).
        for e in [set, clear] {
            let back: Event = serde_json::from_str(&serde_json::to_string(&e).unwrap()).unwrap();
            assert_eq!(back, e);
        }
    }

    #[test]
    fn exit_clears_what_was_running() {
        let mut p = Progress::new();
        p.apply(&state(RunState::Working { progress: None }), 1, false);
        p.apply(
            &start("a", ItemKind::Subagent, None, subagent("Survey")),
            1,
            false,
        );
        p.apply(&plan(&[("Look", PlanStatus::InProgress)], Some("a")), 2, false);
        p.apply(&Event::Exited { code: Some(0) }, 3, false);
        assert!(p.subagent_plans.is_empty());
        assert_eq!(
            (p.activity.current.as_ref(), p.activity.turn_started_ms),
            (None, None)
        );
    }

    #[test]
    fn ask_for_plan_appends_to_the_prompt() {
        assert_eq!(
            with_ask_for_plan(Some("Be brief."), true).unwrap(),
            format!("Be brief.\n\n{ASK_FOR_PLAN}")
        );
        assert_eq!(
            with_ask_for_plan(Some("Be brief."), false).as_deref(),
            Some("Be brief.")
        );
        assert_eq!(with_ask_for_plan(None, true).as_deref(), Some(ASK_FOR_PLAN));
        assert_eq!(with_ask_for_plan(None, false), None);
    }

    #[test]
    fn labels_say_what_an_item_does() {
        use crate::item::{FileChangeKind, FileDiff, ToolKind};
        let tool = |title: &str| ItemDetail::Tool {
            tool: "Read".into(),
            kind: ToolKind::Read,
            title: title.into(),
            input: Value::Null,
            output: None,
            progress: None,
            paths: Vec::new(),
        };
        assert_eq!(label(ItemKind::ToolCall, &tool("src/lib.rs")), "Read: src/lib.rs");
        assert_eq!(label(ItemKind::ToolCall, &tool("  ")), "Read");
        let diff = |path: &str| FileDiff {
            path: path.into(),
            old_path: None,
            kind: FileChangeKind::Update,
            hunks: Vec::new(),
            added: 0,
            removed: 0,
        };
        let change = |files: Vec<FileDiff>| ItemDetail::FileChange {
            tool: "Edit".into(),
            files,
        };
        assert_eq!(
            label(ItemKind::FileChange, &change(vec![diff("a.rs"), diff("b.rs")])),
            "a.rs, b.rs"
        );
        assert_eq!(label(ItemKind::FileChange, &change(Vec::new())), "Edit");
        // A subagent without a description goes by its agent, then its tool.
        assert_eq!(label(ItemKind::Subagent, &subagent("")), "Agent");
        let mut named = subagent(" ");
        if let ItemDetail::Subagent { agent, .. } = &mut named {
            *agent = Some("Explore".into());
        }
        assert_eq!(label(ItemKind::Subagent, &named), "Explore");
        assert_eq!(label(ItemKind::AgentMessage, &ItemDetail::Text), "Writing");
        assert_eq!(label(ItemKind::UserMessage, &ItemDetail::Text), "Prompt");
        assert_eq!(label(ItemKind::ToolCall, &ItemDetail::Text), "");
        // One line, capped.
        assert_eq!(
            label(ItemKind::CommandExecution, &command("\ncargo test\ncargo clippy")),
            "cargo test"
        );
        let long = label(ItemKind::CommandExecution, &command(&"x".repeat(300)));
        assert_eq!(long.chars().count(), LABEL_CHARS);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn an_update_relabels_the_running_item() {
        let mut p = Progress::new();
        p.apply(
            &start("c", ItemKind::CommandExecution, None, command("")),
            1,
            false,
        );
        p.apply(
            &Event::ItemUpdated {
                id: "c".into(),
                detail: command("cargo build"),
                native: Value::Null,
            },
            2,
            false,
        );
        assert_eq!(p.activity.current.as_ref().unwrap().label, "cargo build");
        // An update for an item that isn't running changes nothing but the clock.
        p.apply(
            &Event::ItemUpdated {
                id: "gone".into(),
                detail: command("rm -rf"),
                native: Value::Null,
            },
            3,
            false,
        );
        assert_eq!(p.activity.current.as_ref().unwrap().id, "c");
        assert_eq!(p.activity.last_activity_ms, Some(3));
        // The clock never goes back.
        p.apply(&Event::TurnCompleted, 1, false);
        assert_eq!(p.activity.last_activity_ms, Some(3));
    }

    #[test]
    fn a_markdown_plan_has_no_percent_or_step() {
        let mut p = Progress::new();
        p.apply(
            &Event::Plan(Plan {
                markdown: Some("1. Look\n2. Fix".into()),
                ..Plan::default()
            }),
            1,
            false,
        );
        assert_eq!(p.counts(), Some(PlanCounts::default()));
        assert_eq!((p.percent(), p.current_step()), (None, None));
        let view = serde_json::to_value(p.view()).unwrap();
        assert_eq!(view["percent"], Value::Null);
        assert_eq!(view["counts"]["total"], 0);
    }

    #[test]
    fn an_empty_subagent_plan_drops_it() {
        let mut p = Progress::new();
        p.apply(
            &start("a", ItemKind::Subagent, None, subagent("Survey")),
            1,
            false,
        );
        p.apply(&plan(&[("Look", PlanStatus::Pending)], Some("a")), 2, false);
        assert_eq!(p.subagent_plans.len(), 1);
        p.apply(&plan(&[], Some("a")), 3, false);
        assert!(p.subagent_plans.is_empty());
        assert!(p.is_running("a"), "the subagent itself still runs");
    }

    #[test]
    fn round_trips_through_json() {
        let mut p = Progress::new();
        p.apply(
            &start("c", ItemKind::CommandExecution, None, command("ls")),
            1,
            false,
        );
        p.apply(&plan(&[("A", PlanStatus::Pending)], None), 2, false);
        let back: Progress = serde_json::from_str(&serde_json::to_string(&p).unwrap()).unwrap();
        assert_eq!(back, p);
    }
}
