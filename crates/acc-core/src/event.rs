//! The normalized event stream every driver produces.
//!
//! Items come typed ([`ItemDetail`]) whatever the harness. The harness's own
//! JSON rides along in `native` rather than being dropped, for debugging and
//! harness-specific UI.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::harness::Harness;
use crate::item::ItemDetail;
use crate::state::{BlockKind, SessionState};

fn permission_kind() -> BlockKind {
    BlockKind::Permission
}

/// Identifies an item (message, tool call, file edit, command) within a session.
pub type ItemId = String;

/// One thing that happened in a session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    SessionStarted {
        harness: Harness,
        /// The harness's own session/thread id, used for resume.
        native_id: String,
        model: Option<String>,
    },
    StateChanged(SessionState),
    /// An item began. `detail` is its harness-independent view so far.
    ItemStarted {
        id: ItemId,
        kind: ItemKind,
        /// The subagent run this item belongs to (its [`ItemKind::Subagent`]
        /// item in the same transcript), when it isn't the main conversation's.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent: Option<ItemId>,
        detail: ItemDetail,
        /// When the harness says the item began, in milliseconds since the
        /// Unix epoch (Codex 0.166 times every item); `None` where it doesn't.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        started_at_ms: Option<u64>,
        /// The harness's own JSON for this frame, for debugging and
        /// harness-specific UI. Nothing in ACC's model depends on it. A
        /// user message with images carries ACC's refs to them here as
        /// `images` (see [`crate::image`]); the bytes stay out.
        #[serde(default, skip_serializing_if = "Value::is_null")]
        native: Value,
    },
    /// Text appended to an item: message content, reasoning, or output.
    ItemDelta {
        id: ItemId,
        text: String,
    },
    /// An item changed (status, content, diff) without finishing yet.
    /// `detail` replaces the previous one whole.
    ItemUpdated {
        id: ItemId,
        detail: ItemDetail,
        #[serde(default, skip_serializing_if = "Value::is_null")]
        native: Value,
    },
    /// An item finished. `detail` replaces the previous one whole.
    ItemCompleted {
        id: ItemId,
        status: ItemStatus,
        detail: ItemDetail,
        /// When the harness says the item finished, in milliseconds since
        /// the Unix epoch; `None` where it doesn't.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        completed_at_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Value::is_null")]
        native: Value,
    },
    /// The harness is waiting for an approval. Answer with the request id.
    PermissionRequested {
        request_id: String,
        title: String,
        options: Vec<PermissionOption>,
        /// A question to answer (options are suggested answers, and any
        /// text is accepted as the option id) rather than an approval.
        #[serde(default = "permission_kind")]
        kind: BlockKind,
        /// The tool item this request is about, when the harness says.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        item_id: Option<ItemId>,
        /// The tool call to approve, the same shape whatever the harness
        /// (the item's detail with the request's own arguments merged over
        /// it). `None` for questions and requests about no tool call.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<ItemDetail>,
        /// The harness's own tool input or request parameters, for
        /// debugging and harness-specific UI, and the questions of a
        /// question ([`crate::question::parse`]). Policy doesn't read it.
        #[serde(default, skip_serializing_if = "Value::is_null")]
        native: Value,
        /// Who the harness says decides this request, when it says
        /// (Antigravity's auto review: `user` for a call it escalated).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approval: Option<Approval>,
        /// The harness says the call only reads (Copilot's read-only shell
        /// commands, `_meta["github.com/copilot"].readOnly`). A policy
        /// [`crate::policy::Rule::read_only`] rule can allow these.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        read_only: bool,
    },
    /// Who decided whether a tool item runs without asking: the harness's
    /// own reviewer (Antigravity's `auto` and `accept-edits` modes), or
    /// ACC's [`crate::policy::Policy`]. Becomes the item's
    /// [`crate::transcript::Item::approval`]; a newer one replaces it.
    ItemApproval {
        id: ItemId,
        approval: Approval,
    },
    /// The agent needs the user to log in before a session can open. Comes
    /// with the session's `Blocked { kind: Auth }` state (ACP agents answer
    /// `session/new` with "authentication required"). Run one of `methods`
    /// with [`crate::command::Command::Authenticate`]; a method with a
    /// `terminal` hint wants that command run in a terminal first.
    AuthRequired {
        message: String,
        methods: Vec<AuthMethod>,
    },
    /// A pending request was answered (possibly by another client) or withdrawn.
    PermissionResolved {
        request_id: String,
    },
    Usage(Usage),
    /// Quota or rate-limit state, only where the harness reports it itself.
    Quota(Quota),
    /// The harness named or renamed the session. Becomes the session's
    /// title, over the first-prompt fallback and the title it launched with.
    TitleChanged {
        title: String,
    },
    /// The command palette changed; read it again with `Driver::commands`.
    CommandsChanged,
    /// Options or their current values changed; read them with `Driver::options`.
    OptionsChanged,
    /// Informational text from the harness: warnings, command output, notices.
    Notice {
        message: String,
    },
    /// What a TUI would show in a dialog (MCP servers, status, rules),
    /// with the actions it offers. Answers a palette entry; a newer panel
    /// with the same `id` replaces the old one.
    Panel(Panel),
    /// The agent's to-do list (Codex's turn plan, ACP's plan, Claude's
    /// `TodoWrite` and task tools), for the main conversation or, with
    /// [`Plan::parent`], a subagent's. A newer plan with the same `parent`
    /// and `id` replaces the old one whole, even when it switches between
    /// entries and Markdown; plans with other ids stay.
    Plan(Plan),
    /// The plan with this `id` was cancelled or abandoned (ACP's
    /// `plan_removed`). Only sent for a plan reported before.
    PlanRemoved {
        id: String,
    },
    /// The goal the agent works toward across turns (Codex's thread goal).
    /// `None` clears it.
    Goal {
        goal: Option<Goal>,
    },
    /// The turn's aggregated unified diff so far, for clients that show one
    /// per turn rather than per file-change item. A newer one replaces it.
    TurnDiff {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        diff: String,
    },
    /// The last event of a turn, on every harness: the state the turn ended
    /// in (done, error, idle, waiting) has already been reported.
    TurnCompleted,
    Exited {
        code: Option<i32>,
    },
    /// A frame the driver didn't understand. Kept for debugging and forward-compat.
    Unrecognized {
        raw: String,
    },
    /// A harness-native update with no common shape yet (extension
    /// notifications), passed through for UIs.
    Native {
        kind: String,
        #[serde(default, skip_serializing_if = "Value::is_null")]
        payload: Value,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    UserMessage,
    AgentMessage,
    Reasoning,
    ToolCall,
    CommandExecution,
    FileChange,
    /// A tool call that runs another agent (Claude's `Agent`, Codex's
    /// collab tools, opencode's `task`, pi's `subagent`). Items of the child
    /// conversation carry this item's id as their `parent`.
    Subagent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    Running,
    Completed,
    Failed,
}

/// One way the agent offers to log in (ACP `authMethods` in `initialize`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthMethod {
    /// What [`crate::command::Command::Authenticate`] takes.
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// A login command to run in a terminal on the agent's host before
    /// authenticating (ACP `_meta["terminal-auth"]`; Copilot `copilot login`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<TerminalAuth>,
}

/// A command that logs in interactively, to run in a terminal.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TerminalAuth {
    pub command: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Extra environment variables for the command.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub env: std::collections::BTreeMap<String, String>,
    /// What to call the terminal or its button.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionOption {
    pub id: String,
    pub label: String,
    /// What answering with this option does, when the harness says (ACP's
    /// option kinds, mapped from each harness's own decisions).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<PermissionOptionKind>,
}

impl PermissionOption {
    pub fn new(id: impl Into<String>, label: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            kind: None,
        }
    }

    pub fn with_kind(mut self, kind: PermissionOptionKind) -> Self {
        self.kind = Some(kind);
        self
    }
}

/// Who decided whether a tool call runs, and why, as far as anyone says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Approval {
    pub approved_by: ApprovedBy,
    /// The harness's own name for what made it decide (Antigravity's
    /// `trigger.type`, such as `default_fallback`), when it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    /// The harness's permission mode it decided in (`auto`,
    /// `accept-edits`), when it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
}

/// Who approves a tool call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovedBy {
    /// The harness approved it on its own, without asking.
    Agent,
    /// The harness escalated it: a person answers its permission request.
    User,
    /// One of ACC's [`crate::policy::Policy`] rules answered the request.
    Policy,
}

/// What a permission option does.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
}

/// Token, cost and context usage as reported by the harness itself.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_read_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub cost_usd: Option<f64>,
    pub context_used: Option<u64>,
    pub context_window: Option<u64>,
    /// A running total in a unit other than US dollars (Copilot's AI
    /// Credits), never added to [`Self::cost_usd`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other_cost: Option<Cost>,
}

/// An amount in the harness's own unit: an ISO 4217 code or its own name.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Cost {
    pub amount: f64,
    pub currency: String,
}

/// A harness-reported quota snapshot. ACC never fetches quota itself.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Quota {
    /// Account the harness reports the quota for, so sessions on one plan share a bar.
    pub account: Option<String>,
    pub plan: Option<String>,
    pub windows: Vec<QuotaWindow>,
}

/// One rate-limit window, such as Claude's five-hour or Codex's primary window.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QuotaWindow {
    /// The harness's own name for the window (`five_hour`, `primary`, ...).
    pub id: String,
    /// 0–100.
    pub used_percent: Option<f64>,
    pub window_minutes: Option<u64>,
    /// Seconds since the Unix epoch.
    pub resets_at: Option<u64>,
    /// Harness status such as `allowed`, `allowed_warning` or `rejected`.
    pub status: Option<String>,
}

/// The agent's to-do list, whole: a checklist in `entries`, or a
/// Markdown document in `markdown`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Plan {
    /// Which plan this is, when the harness keeps several (ACP's `planId`).
    /// `None` is the session's single unnamed plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Empty when the plan is a Markdown document.
    pub entries: Vec<PlanEntry>,
    /// The whole plan as Markdown, when the harness sends one (ACP's
    /// `markdown` plans) instead of entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub markdown: Option<String>,
    /// The absolute path of the file that holds a Markdown plan, when it
    /// has one. Not needed to show the plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// Why the plan is what it is, when the harness says (Codex).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explanation: Option<String>,
    /// The subagent run (its [`ItemKind::Subagent`] item) this plan
    /// belongs to; `None` for the main conversation's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<ItemId>,
}

impl Plan {
    /// A harness's list of entries, each naming its text under `text`
    /// (Codex's `step`, ACP's and Claude's `content`) beside `status` and,
    /// on ACP, `priority`. Entries without text are dropped.
    pub(crate) fn from_list(list: Option<&Value>, text: &str) -> Self {
        let str_at = |e: &Value, k: &str| e.get(k).and_then(Value::as_str).map(str::to_owned);
        let entries = list
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|e| {
                Some(PlanEntry {
                    content: str_at(e, text)?,
                    status: PlanStatus::parse(str_at(e, "status").as_deref()),
                    priority: PlanPriority::parse(str_at(e, "priority").as_deref()),
                    id: str_at(e, "id").filter(|s| !s.is_empty()),
                    active: str_at(e, "activeForm").filter(|s| !s.is_empty()),
                })
            })
            .collect();
        Self {
            entries,
            ..Self::default()
        }
    }

    /// The same plan, for the subagent run `parent` (or the main
    /// conversation with `None`).
    pub fn with_parent(mut self, parent: Option<ItemId>) -> Self {
        self.parent = parent;
        self
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanEntry {
    pub content: String,
    pub status: PlanStatus,
    /// Only ACP agents rank their entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<PlanPriority>,
    /// The harness's id for the entry, where it has one (Claude's tasks).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// What the entry reads as while it is in progress ("Running tests"),
    /// where the harness says (Claude's `activeForm`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
}

impl PlanEntry {
    pub fn new(content: impl Into<String>, status: PlanStatus) -> Self {
        Self {
            content: content.into(),
            status,
            ..Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
}

impl PlanStatus {
    /// A harness's status string: ACP's and Claude's `in_progress`, Codex's
    /// `inProgress`. Anything unknown counts as pending.
    pub(crate) fn parse(s: Option<&str>) -> Self {
        match s {
            Some("in_progress" | "inProgress") => Self::InProgress,
            Some("completed") => Self::Completed,
            _ => Self::Pending,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanPriority {
    High,
    Medium,
    Low,
}

impl PlanPriority {
    fn parse(s: Option<&str>) -> Option<Self> {
        match s? {
            "high" => Some(Self::High),
            "medium" => Some(Self::Medium),
            "low" => Some(Self::Low),
            _ => None,
        }
    }
}

/// A goal the agent pursues across turns until it is met or stopped.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Goal {
    pub objective: String,
    pub status: GoalStatus,
    /// Tokens spent on the goal so far, where the harness counts them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_used: Option<u64>,
    /// The token budget the goal stops at, if one was set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_budget: Option<u64>,
    /// Seconds spent on the goal so far, where the harness counts them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_used_s: Option<u64>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    #[default]
    Active,
    Paused,
    /// The agent can't go on without the user.
    Blocked,
    /// Stopped by the account's usage limit.
    UsageLimited,
    /// Stopped by the goal's own token budget.
    BudgetLimited,
    Complete,
}

impl GoalStatus {
    /// Codex's status word (`usageLimited`, ...); unknown words count as active.
    pub(crate) fn parse(s: Option<&str>) -> Self {
        match s {
            Some("paused") => Self::Paused,
            Some("blocked") => Self::Blocked,
            Some("usageLimited" | "usage_limited") => Self::UsageLimited,
            Some("budgetLimited" | "budget_limited") => Self::BudgetLimited,
            Some("complete" | "completed") => Self::Complete,
            _ => Self::Active,
        }
    }
}

/// A dialog's content in a shape any client can draw: sections of rows,
/// each row with optional actions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Panel {
    /// The palette entry it answers, e.g. `mcp`.
    pub id: String,
    pub title: String,
    pub sections: Vec<PanelSection>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelSection {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub rows: Vec<PanelRow>,
    /// Actions for the section as a whole, such as "Add rule".
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<PanelAction>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelRow {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<PanelAction>,
}

/// A button: runs `Command::Invoke { name: command, args }`. With `prompt`,
/// the client first asks for text and appends it to `args` after a space.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PanelAction {
    pub label: String,
    pub command: String,
    pub args: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub destructive: bool,
}

impl PanelAction {
    pub fn new(label: impl Into<String>, command: impl Into<String>, args: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            command: command.into(),
            args: args.into(),
            ..Self::default()
        }
    }
}
